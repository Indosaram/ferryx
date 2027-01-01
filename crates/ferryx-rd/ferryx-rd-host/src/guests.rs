//! Local host controls. The standalone daemon has no host-control IPC server;
//! listing/kicking sessions and driving consent are library API-only operations.
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

use ferryx_rd_proto::{
    ControlOwnerChanged, GuestPermissions, HostStatus, InputEventType, PairingTrust,
    ReleaseControlResponse, SecureAttentionResult, SessionEndReason, ShareScope,
    TakeControlResponse,
};

#[derive(Debug, Clone)]
pub struct GuestSession {
    pub id: String,
    pub pairing_id: String,
    pub name: String,
    pub peer: SocketAddr,
    pub trust: PairingTrust,
    pub connected_at: Instant,
}

#[derive(Debug, Clone)]
pub enum HostEvent {
    GuestConnected(GuestSession),
    GuestDisconnected(GuestSession),
    ConsentRequested(PendingRequest),
    /// Who owns input now; `None` when no guest may send it.
    ControlOwnerChanged(Option<GuestSession>),
}

#[derive(Debug, Clone)]
pub struct PendingRequest {
    pub id: String,
    pub name: String,
    pub expires_at: Instant,
}

pub trait SecureAttentionHandler: Send + Sync {
    /// Called only for a locally authorized owner, never ordinary key injection.
    fn request(&self, guest: &GuestSession) -> SecureAttentionResult;
}

pub(crate) enum GuestCommand {
    End(SessionEndReason),
    Status(HostStatus),
    Permissions(GuestPermissions),
    Control {
        change: ControlOwnerChanged,
        handover: Handover,
    },
}

/// Keeps the new owner's input back until nobody else holds a key or button.
pub(crate) enum Handover {
    /// For a guest without input: dropped once what it held is released.
    Release(mpsc::Sender<()>),
    /// For the new owner: closes once every other guest has dropped its sender.
    Await(mpsc::Receiver<()>),
}

#[derive(Default)]
pub struct GuestRegistry {
    state: Mutex<RegistryState>,
    store: Option<crate::session::PairingStore>,
}

#[derive(Default)]
struct RegistryState {
    sessions: BTreeMap<String, (GuestSession, mpsc::Sender<GuestCommand>)>,
    events: Vec<mpsc::Sender<HostEvent>>,
    pending: BTreeMap<String, (PendingRequest, mpsc::SyncSender<Option<PairingTrust>>)>,
    sas: Option<Arc<dyn SecureAttentionHandler>>,
    /// Session IDs of the guests whose own grant lets them drive the desktop.
    drivers: BTreeSet<String>,
    /// Session ID of the one guest that may send input. Always one of `drivers`, and only missing
    /// when there are none or the local user ended every session.
    owner: Option<String>,
}

impl RegistryState {
    fn control_for(&self, id: &str) -> ControlOwnerChanged {
        ControlOwnerChanged {
            owner_id: self.owner.clone().unwrap_or_default(),
            is_you: self.owner.as_deref() == Some(id),
        }
    }

    fn owner_session(&self) -> Option<GuestSession> {
        let (guest, _) = self.sessions.get(self.owner.as_ref()?)?;
        Some(guest.clone())
    }

    /// The driver connected longest, other than `leaving`.
    fn successor(&self, leaving: &str) -> Option<String> {
        self.sessions
            .values()
            .map(|(guest, _)| guest)
            .filter(|guest| guest.id != leaving && self.drivers.contains(&guest.id))
            .min_by_key(|guest| (guest.connected_at, &guest.id))
            .map(|guest| guest.id.clone())
    }

    /// Moves ownership and tells every guest and the local user, once per change.
    fn set_owner(&mut self, owner: Option<String>) {
        if self.owner == owner {
            return;
        }
        self.owner = owner;
        let (release, released) = mpsc::channel();
        let mut released = Some(released);
        for (id, (_, tx)) in &self.sessions {
            let change = self.control_for(id);
            let handover = match released.take_if(|_| change.is_you) {
                Some(released) => Handover::Await(released),
                None => Handover::Release(release.clone()),
            };
            let _ = tx.send(GuestCommand::Control { change, handover });
        }
        let owner = self.owner_session();
        crate::host_log(&match &owner {
            Some(guest) => format!("input control owner: {} ({})", guest.name, guest.id),
            None => "input control owner: nobody".to_owned(),
        });
        self.events.retain(|tx| {
            tx.send(HostEvent::ControlOwnerChanged(owner.clone()))
                .is_ok()
        });
    }
}

impl GuestRegistry {
    pub(crate) fn with_store(store: crate::session::PairingStore) -> Self {
        Self {
            state: Mutex::new(RegistryState::default()),
            store: Some(store),
        }
    }

    pub fn set_guest_permissions(
        &self,
        pairing_id: &str,
        permissions: GuestPermissions,
    ) -> Result<(), crate::session::SessionError> {
        if let Some(store) = &self.store {
            if store.load(pairing_id)?.is_some() {
                let (trust, _) = store.authorization(pairing_id)?;
                store.set_authorization(pairing_id, trust, Some(permissions))?;
            }
        }
        self.permissions(pairing_id, permissions);
        Ok(())
    }

    pub fn sessions(&self) -> Vec<GuestSession> {
        self.state
            .lock()
            .expect("guest registry poisoned")
            .sessions
            .values()
            .map(|(g, _)| g.clone())
            .collect()
    }

    pub fn subscribe(&self) -> mpsc::Receiver<HostEvent> {
        let (tx, rx) = mpsc::channel();
        self.state
            .lock()
            .expect("guest registry poisoned")
            .events
            .push(tx);
        rx
    }

    pub fn kick(&self, id: &str) -> bool {
        self.state
            .lock()
            .expect("guest registry poisoned")
            .sessions
            .get(id)
            .is_some_and(|(_, tx)| tx.send(GuestCommand::End(SessionEndReason::Kicked)).is_ok())
    }

    pub fn kick_all(&self) -> usize {
        self.state
            .lock()
            .expect("guest registry poisoned")
            .sessions
            .values()
            .filter(|(_, tx)| tx.send(GuestCommand::End(SessionEndReason::Kicked)).is_ok())
            .count()
    }

    /// The guest that owns input, for the host's local user.
    pub fn control_owner(&self) -> Option<GuestSession> {
        self.state
            .lock()
            .expect("guest registry poisoned")
            .owner_session()
    }

    /// The local user takes the desktop back: nobody owns input any more and every session
    /// ends. Returns how many sessions were told to end.
    pub fn revoke_all_control(&self) -> usize {
        self.state
            .lock()
            .expect("guest registry poisoned")
            .set_owner(None);
        self.kick_all()
    }

    /// Gives input to session `id` and takes it from everybody else, when the session's own
    /// grant allows driving.
    pub(crate) fn take_control(&self, id: &str) -> TakeControlResponse {
        let mut state = self.state.lock().expect("guest registry poisoned");
        let granted = state.drivers.contains(id);
        if granted {
            state.set_owner(Some(id.to_owned()));
        }
        TakeControlResponse {
            granted,
            owner_id: state.owner.clone().unwrap_or_default(),
        }
    }

    /// Hands input to the other driver connected longest. Without one the owner keeps it, so
    /// that there is always an owner.
    pub(crate) fn release_control(&self, id: &str) -> ReleaseControlResponse {
        let mut state = self.state.lock().expect("guest registry poisoned");
        let next = (state.owner.as_deref() == Some(id))
            .then(|| state.successor(id))
            .flatten();
        let released = next.is_some();
        if released {
            state.set_owner(next);
        }
        ReleaseControlResponse { released }
    }

    /// Follows a change of what session `id`'s own grant allows. An owner that may no longer
    /// drive passes input on; a guest that now may gets it when nobody has it.
    pub(crate) fn set_may_control(&self, id: &str, may_control: bool) {
        let mut state = self.state.lock().expect("guest registry poisoned");
        if may_control {
            state.drivers.insert(id.to_owned());
            if state.owner.is_none() {
                state.set_owner(Some(id.to_owned()));
            }
        } else {
            state.drivers.remove(id);
            if state.owner.as_deref() == Some(id) {
                let next = state.successor(id);
                state.set_owner(next);
            }
        }
    }

    pub fn pending_requests(&self) -> Vec<PendingRequest> {
        self.state
            .lock()
            .expect("guest registry poisoned")
            .pending
            .values()
            .filter(|(p, _)| Instant::now() < p.expires_at)
            .map(|(p, _)| p.clone())
            .collect()
    }

    pub fn respond(&self, id: &str, trust: Option<PairingTrust>) -> bool {
        let mut state = self.state.lock().expect("guest registry poisoned");
        let Some((request, tx)) = state.pending.remove(id) else {
            return false;
        };
        Instant::now() < request.expires_at && tx.try_send(trust).is_ok()
    }

    pub fn set_secure_attention_handler(&self, handler: Arc<dyn SecureAttentionHandler>) {
        self.state.lock().expect("guest registry poisoned").sas = Some(handler);
    }

    pub(crate) fn secure_attention(&self, guest: &GuestSession) -> SecureAttentionResult {
        if !cfg!(target_os = "windows") {
            return SecureAttentionResult::Unsupported;
        }
        if guest.trust != PairingTrust::Owner {
            return SecureAttentionResult::PermissionDenied;
        }
        let handler = self
            .state
            .lock()
            .expect("guest registry poisoned")
            .sas
            .clone();
        handler.map_or(SecureAttentionResult::Unsupported, |h| h.request(guest))
    }

    pub(crate) fn permissions(&self, pairing_id: &str, permissions: GuestPermissions) {
        for (guest, tx) in self
            .state
            .lock()
            .expect("guest registry poisoned")
            .sessions
            .values()
        {
            if guest.pairing_id == pairing_id {
                let _ = tx.send(GuestCommand::Permissions(permissions));
            }
        }
    }

    pub(crate) fn request(
        &self,
        request: PendingRequest,
        tx: mpsc::SyncSender<Option<PairingTrust>>,
    ) {
        let mut state = self.state.lock().expect("guest registry poisoned");
        state
            .pending
            .insert(request.id.clone(), (request.clone(), tx));
        state.events.retain(|tx| {
            tx.send(HostEvent::ConsentRequested(request.clone()))
                .is_ok()
        });
    }

    pub(crate) fn finish_request(&self, id: &str) {
        self.state
            .lock()
            .expect("guest registry poisoned")
            .pending
            .remove(id);
    }

    /// Registers a session. The first one whose grant allows driving owns input; later ones are
    /// view-only until they take control.
    pub(crate) fn join(
        self: &Arc<Self>,
        guest: GuestSession,
        may_control: bool,
    ) -> (GuestGuard, mpsc::Receiver<GuestCommand>) {
        let (tx, rx) = mpsc::channel();
        let mut state = self.state.lock().expect("guest registry poisoned");
        state.sessions.insert(guest.id.clone(), (guest.clone(), tx));
        state
            .events
            .retain(|tx| tx.send(HostEvent::GuestConnected(guest.clone())).is_ok());
        publish_status(&state);
        crate::host_log(&format!("guest connected: {} ({})", guest.name, guest.id));
        if may_control {
            state.drivers.insert(guest.id.clone());
            if state.owner.is_none() {
                state.set_owner(Some(guest.id.clone()));
            }
        }
        (
            GuestGuard {
                control: state.control_for(&guest.id),
                registry: self.clone(),
                id: guest.id,
            },
            rx,
        )
    }
}

fn publish_status(state: &RegistryState) {
    let status = HostStatus {
        guest_names: state
            .sessions
            .values()
            .map(|(g, _)| g.name.clone())
            .collect(),
    };
    for (_, tx) in state.sessions.values() {
        let _ = tx.send(GuestCommand::Status(status.clone()));
    }
}

pub(crate) struct GuestGuard {
    /// Who owned input when the guest joined; later changes arrive as commands.
    pub(crate) control: ControlOwnerChanged,
    registry: Arc<GuestRegistry>,
    id: String,
}

impl Drop for GuestGuard {
    fn drop(&mut self) {
        let mut state = self.registry.state.lock().expect("guest registry poisoned");
        if let Some((guest, _)) = state.sessions.remove(&self.id) {
            state.drivers.remove(&self.id);
            crate::host_log(&format!(
                "guest disconnected: {} ({})",
                guest.name, guest.id
            ));
            state
                .events
                .retain(|tx| tx.send(HostEvent::GuestDisconnected(guest.clone())).is_ok());
            if state.owner.as_deref() == Some(&self.id) {
                let next = state.successor(&self.id);
                state.set_owner(next);
            }
            publish_status(&state);
        }
    }
}

pub(crate) fn intersect(a: GuestPermissions, b: GuestPermissions) -> GuestPermissions {
    GuestPermissions {
        keyboard: a.keyboard && b.keyboard,
        mouse: a.mouse && b.mouse,
        gamepad: a.gamepad && b.gamepad,
        clipboard: a.clipboard && b.clipboard,
        audio: a.audio && b.audio,
    }
}

/// What a share grant of `scope` lets its holder do. Store it as the pairing's permissions
/// ([`GuestRegistry::set_guest_permissions`]): the host then refuses a watcher's input and
/// `TakeControl` on its own, also after a restart.
pub fn scope_permissions(scope: ShareScope) -> GuestPermissions {
    let control = scope == ShareScope::Control;
    GuestPermissions {
        keyboard: control,
        mouse: control,
        gamepad: control,
        clipboard: control,
        audio: true,
    }
}

/// Whether a guest with these permissions drives the desktop at all, and so may own input.
pub(crate) fn may_control(p: GuestPermissions) -> bool {
    p.keyboard || p.mouse
}

/// The part of `granted` a guest keeps under the current ownership: input is the owner's alone.
pub(crate) fn under_control(
    granted: GuestPermissions,
    control: &ControlOwnerChanged,
) -> GuestPermissions {
    if control.is_you {
        return granted;
    }
    GuestPermissions {
        keyboard: false,
        mouse: false,
        gamepad: false,
        ..granted
    }
}

pub(crate) fn allows(p: GuestPermissions, event: InputEventType) -> bool {
    use InputEventType::*;
    match event {
        KeyDown | KeyUp | FlagsChanged | UnicodeChar => p.keyboard,
        GamepadAxis | GamepadButtonDown | GamepadButtonUp => p.gamepad,
        // The host already dropped what a guest held when it lost its last input permission.
        Reset => p.keyboard || p.mouse || p.gamepad,
        _ => p.mouse,
    }
}

/// Starts the pairing ID of every share, so the host knows a share from a device's own pairing.
pub const SHARE_PAIRING_PREFIX: &str = "SHARE-";

/// Whether `pairing_id` belongs to a share. A share is used only through the gateway, which
/// bridges its relay session over loopback.
pub(crate) fn is_share_pairing(pairing_id: &str) -> bool {
    pairing_id.starts_with(SHARE_PAIRING_PREFIX)
}

pub(crate) fn valid_trust(trust: PairingTrust, now: u64) -> bool {
    match trust {
        PairingTrust::Owner => true,
        PairingTrust::GuestOnce => false,
        PairingTrust::GuestExpiring { expires_at_unix_ms } => now < expires_at_unix_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guest(id: &str) -> GuestSession {
        GuestSession {
            id: id.into(),
            pairing_id: id.into(),
            name: "same name".into(),
            peer: "127.0.0.1:1234".parse().unwrap(),
            trust: PairingTrust::Owner,
            connected_at: Instant::now(),
        }
    }

    #[test]
    fn targeted_kick_keeps_other_session_registered() {
        let registry = Arc::new(GuestRegistry::default());
        let (_a, a) = registry.join(guest("a"), true);
        let (_b, b) = registry.join(guest("b"), true);
        while a.try_recv().is_ok() {}
        while b.try_recv().is_ok() {}
        assert!(registry.kick("a"));
        assert!(matches!(
            a.try_recv(),
            Ok(GuestCommand::End(SessionEndReason::Kicked))
        ));
        assert!(b.try_recv().is_err());
        assert_eq!(registry.sessions().len(), 2);
    }

    #[test]
    fn kick_all_targets_each_session() {
        let registry = Arc::new(GuestRegistry::default());
        let (_a, a) = registry.join(guest("a"), true);
        let (_b, b) = registry.join(guest("b"), true);
        while a.try_recv().is_ok() {}
        while b.try_recv().is_ok() {}
        assert_eq!(registry.kick_all(), 2);
        assert!(matches!(
            a.try_recv(),
            Ok(GuestCommand::End(SessionEndReason::Kicked))
        ));
        assert!(matches!(
            b.try_recv(),
            Ok(GuestCommand::End(SessionEndReason::Kicked))
        ));
    }

    #[test]
    fn join_leave_publishes_complete_occupancy_and_named_events() {
        let registry = Arc::new(GuestRegistry::default());
        let events = registry.subscribe();
        let (_a, a) = registry.join(guest("a"), false);
        let (b, _) = registry.join(guest("b"), false);
        assert!(matches!(a.try_recv(), Ok(GuestCommand::Status(s)) if s.active_guest_count() == 1));
        assert!(
            matches!(a.try_recv(), Ok(GuestCommand::Status(s)) if s.guest_names == vec!["same name", "same name"])
        );
        drop(b);
        assert!(matches!(a.try_recv(), Ok(GuestCommand::Status(s)) if s.active_guest_count() == 1));
        assert!(matches!(events.try_recv(), Ok(HostEvent::GuestConnected(g)) if g.id == "a"));
        assert!(matches!(events.try_recv(), Ok(HostEvent::GuestConnected(g)) if g.id == "b"));
        assert!(
            matches!(events.try_recv(), Ok(HostEvent::GuestDisconnected(g)) if g.name == "same name")
        );
    }

    fn control_changes(rx: &mpsc::Receiver<GuestCommand>) -> Vec<(String, bool)> {
        rx.try_iter()
            .filter_map(|command| match command {
                GuestCommand::Control { change, .. } => Some((change.owner_id, change.is_you)),
                _ => None,
            })
            .collect()
    }

    fn owner(registry: &GuestRegistry) -> Option<String> {
        registry.control_owner().map(|guest| guest.id)
    }

    #[test]
    fn control_moves_between_guests_and_every_transition_is_broadcast() {
        let registry = Arc::new(GuestRegistry::default());
        let events = registry.subscribe();
        // The first guest owns input at once, later ones join view-only.
        let (a_guard, a) = registry.join(guest("a"), true);
        assert!(a_guard.control.is_you);
        let (b_guard, b) = registry.join(guest("b"), true);
        assert_eq!(b_guard.control.owner_id, "a");
        assert!(!b_guard.control.is_you);
        assert_eq!(control_changes(&a), [("a".into(), true)]);

        // Taking what one already owns changes nothing and tells nobody.
        assert!(registry.take_control("a").granted);
        assert!(control_changes(&a).is_empty());
        assert!(!registry.release_control("b").released);

        assert_eq!(
            registry.take_control("b"),
            TakeControlResponse {
                granted: true,
                owner_id: "b".into()
            }
        );
        // B's turn starts once A has let go of what it held.
        let Some(GuestCommand::Control {
            change,
            handover: Handover::Await(released),
        }) = b.try_iter().last()
        else {
            panic!("the new owner does not wait for the others");
        };
        assert!(change.is_you);
        assert_eq!(released.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(control_changes(&a), [("b".into(), false)]);
        assert_eq!(released.try_recv(), Err(mpsc::TryRecvError::Disconnected));

        // Releasing hands input on, never to everybody.
        assert!(registry.release_control("b").released);
        assert_eq!(control_changes(&a), [("a".into(), true)]);
        assert_eq!(control_changes(&b), [("a".into(), false)]);

        // So does an owner that disconnects.
        drop(a_guard);
        assert_eq!(control_changes(&b), [("b".into(), true)]);
        // Alone, there is nobody to hand input to.
        assert!(!registry.release_control("b").released);
        assert_eq!(owner(&registry).as_deref(), Some("b"));
        drop(b_guard);
        let owners: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                HostEvent::ControlOwnerChanged(owner) => Some(owner.map(|guest| guest.id)),
                _ => None,
            })
            .collect();
        assert_eq!(
            owners,
            [
                Some("a".into()),
                Some("b".into()),
                Some("a".into()),
                Some("b".into()),
                None
            ]
        );
    }

    #[test]
    fn released_control_goes_to_the_other_guest_connected_longest() {
        let registry = Arc::new(GuestRegistry::default());
        let start = Instant::now();
        let joined = |id: &str, after: u64| GuestSession {
            connected_at: start + std::time::Duration::from_secs(after),
            ..guest(id)
        };
        let (_c, _c_rx) = registry.join(joined("c", 0), true);
        let (_watcher, _watcher_rx) = registry.join(joined("0", 1), false);
        let (_b, _b_rx) = registry.join(joined("b", 2), true);
        let (_a, _a_rx) = registry.join(joined("a", 3), true);
        assert_eq!(owner(&registry).as_deref(), Some("c"));
        assert!(registry.release_control("c").released);
        assert_eq!(owner(&registry).as_deref(), Some("b"));
        assert!(registry.release_control("b").released);
        assert_eq!(owner(&registry).as_deref(), Some("c"));
    }

    #[test]
    fn only_a_guest_that_may_drive_ever_owns_input() {
        let registry = Arc::new(GuestRegistry::default());
        let watcher = scope_permissions(ShareScope::Watch);
        let (watcher_guard, _watcher_rx) = registry.join(guest("watcher"), may_control(watcher));
        assert_eq!(watcher_guard.control, ControlOwnerChanged::default());
        assert!(!registry.take_control("watcher").granted);
        let (_a, a) = registry.join(guest("a"), true);
        assert_eq!(owner(&registry).as_deref(), Some("a"));
        control_changes(&a);
        assert_eq!(
            registry.take_control("watcher"),
            TakeControlResponse {
                granted: false,
                owner_id: "a".into()
            }
        );
        assert!(!registry.take_control("gone").granted);
        assert!(!registry.release_control("a").released);
        assert!(control_changes(&a).is_empty());
        for event in [
            InputEventType::KeyDown,
            InputEventType::MouseMove,
            InputEventType::GamepadAxis,
            InputEventType::Reset,
        ] {
            assert!(!allows(watcher, event), "{event:?}");
        }

        // An owner that loses its grant passes input on, and a new grant fills a vacancy only.
        let (_b, _b_rx) = registry.join(guest("b"), true);
        registry.set_may_control("a", false);
        assert_eq!(owner(&registry).as_deref(), Some("b"));
        registry.set_may_control("b", false);
        assert_eq!(owner(&registry), None);
        registry.set_may_control("a", true);
        registry.set_may_control("b", true);
        assert_eq!(owner(&registry).as_deref(), Some("a"));
    }

    #[test]
    fn a_guest_has_input_only_while_it_owns_it() {
        let granted = scope_permissions(ShareScope::Control);
        let held = |owner_id: &str, is_you| {
            under_control(
                granted,
                &ControlOwnerChanged {
                    owner_id: owner_id.into(),
                    is_you,
                },
            )
        };
        assert_eq!(held("a", true), granted);
        for view_only in [held("b", false), held("", false)] {
            assert!(!view_only.keyboard && !view_only.mouse && !view_only.gamepad);
            assert!(view_only.clipboard && view_only.audio);
        }
    }

    #[test]
    fn revoke_all_control_frees_ownership_and_ends_every_session() {
        let registry = Arc::new(GuestRegistry::default());
        let (a_guard, a) = registry.join(guest("a"), true);
        let (_b, b) = registry.join(guest("b"), true);
        assert_eq!(registry.revoke_all_control(), 2);
        // Input does not move to the session that happens to end last.
        drop(a_guard);
        assert!(registry.control_owner().is_none());
        for rx in [a, b] {
            assert!(rx
                .try_iter()
                .any(|command| matches!(command, GuestCommand::End(SessionEndReason::Kicked))));
        }
    }

    #[test]
    fn expired_consent_cannot_be_approved() {
        let registry = GuestRegistry::default();
        let (tx, rx) = mpsc::sync_channel(1);
        registry.request(
            PendingRequest {
                id: "r".into(),
                name: "guest".into(),
                expires_at: Instant::now(),
            },
            tx,
        );
        assert!(!registry.respond("r", Some(PairingTrust::Owner)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn consent_delivers_explicit_host_trust() {
        let registry = GuestRegistry::default();
        let (tx, rx) = mpsc::sync_channel(1);
        registry.request(
            PendingRequest {
                id: "r".into(),
                name: "guest".into(),
                expires_at: Instant::now() + std::time::Duration::from_secs(60),
            },
            tx,
        );
        assert!(registry.respond("r", Some(PairingTrust::GuestOnce)));
        assert_eq!(rx.try_recv().unwrap(), Some(PairingTrust::GuestOnce));
        assert!(registry.pending_requests().is_empty());
    }

    #[test]
    fn permissions_cannot_exceed_ceiling_and_gate_categories() {
        let grant = GuestPermissions {
            keyboard: true,
            mouse: true,
            gamepad: true,
            clipboard: true,
            audio: true,
        };
        let ceiling = GuestPermissions {
            keyboard: false,
            mouse: true,
            gamepad: false,
            clipboard: false,
            audio: false,
        };
        let effective = intersect(grant, ceiling);
        assert_eq!(effective, ceiling);
        assert!(!allows(effective, InputEventType::KeyDown));
        assert!(allows(effective, InputEventType::MouseMove));
        assert!(!allows(effective, InputEventType::GamepadButtonDown));
        assert!(allows(effective, InputEventType::Reset));
    }

    #[test]
    fn guest_once_and_expired_guests_never_reconnect() {
        assert!(valid_trust(PairingTrust::Owner, u64::MAX));
        assert!(!valid_trust(PairingTrust::GuestOnce, 0));
        assert!(valid_trust(
            PairingTrust::GuestExpiring {
                expires_at_unix_ms: 10
            },
            9
        ));
        assert!(!valid_trust(
            PairingTrust::GuestExpiring {
                expires_at_unix_ms: 10
            },
            10
        ));
    }

    #[test]
    fn secure_attention_requires_owner_and_native_broker() {
        let registry = GuestRegistry::default();
        let mut guest = guest("a");
        guest.trust = PairingTrust::GuestOnce;
        assert_eq!(
            registry.secure_attention(&guest),
            if cfg!(target_os = "windows") {
                SecureAttentionResult::PermissionDenied
            } else {
                SecureAttentionResult::Unsupported
            }
        );
        guest.trust = PairingTrust::Owner;
        assert_eq!(
            registry.secure_attention(&guest),
            SecureAttentionResult::Unsupported
        );
    }
}
