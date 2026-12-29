//! The daemon's side of the vault's peer gate: ties an agent-surface connection to a pane by the
//! kernel's view of its process, reusing the supervisor peer rule.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use ferryx_vault::peer_gate::{GatedPeer, PeerConnection, PeerGate, PeerStanding};
use parking_lot::RwLock;

use super::launch_profiles::LaunchProfileStore;
use super::session_service::SessionMetaTable;
#[cfg(not(windows))]
use super::supervisor_peer::ProcTable as _;
use super::supervisor_peer::{self, PaneSet, PeerOrigin};
use crate::terminal::TerminalService;

#[derive(Clone)]
pub struct DaemonVaultGate {
    pub terminal_service: Arc<TerminalService>,
    pub session_metadata: Arc<RwLock<SessionMetaTable>>,
    pub launch_profiles: LaunchProfileStore,
    pub barred_spawns: Arc<AtomicUsize>,
}

struct Connection {
    gate: DaemonVaultGate,
    origin: PeerOrigin,
}

impl GatedPeer for Connection {
    fn standing(&self, principal: Option<&str>) -> PeerStanding {
        self.gate.standing(self.origin, principal)
    }
}

impl PeerGate for DaemonVaultGate {
    fn accept(&self, connection: PeerConnection) -> Box<dyn GatedPeer> {
        #[cfg(unix)]
        let origin = {
            let PeerConnection::Unix(descriptor) = connection;
            supervisor_peer::identify(supervisor_peer::peer_pid(descriptor))
        };
        #[cfg(windows)]
        let origin = {
            let PeerConnection::Loopback { peer, listening } = connection;
            super::supervisor_peer_win::sys::identify(peer, listening)
        };
        #[cfg(not(any(unix, windows)))]
        let origin = PeerOrigin::Unknown;
        Box::new(Connection {
            gate: self.clone(),
            origin,
        })
    }
}

impl DaemonVaultGate {
    /// Where `origin` stands for the vault, from the panes as they are now. Blocking.
    pub fn standing(&self, origin: PeerOrigin, principal: Option<&str>) -> PeerStanding {
        let PeerOrigin::Process(peer) = origin else {
            return PeerStanding::Detached;
        };
        #[cfg(windows)]
        let Some(table) = super::supervisor_peer_win::sys::SystemWinProcs::snapshot() else {
            return PeerStanding::Barred;
        };
        #[cfg(not(windows))]
        let table = supervisor_peer::SystemProcs;

        let within = |pids: Vec<u32>| {
            !pids.is_empty()
                && supervisor_peer::refusal(origin, &PaneSet::of(pids, &table), &table).is_some()
        };
        let Ok(barred) = self.launch_profiles.barred_pids() else {
            return PeerStanding::Barred;
        };
        if within(barred) {
            return PeerStanding::Barred;
        }

        let recorded = self.session_metadata.read();
        let mut panes = Vec::new();
        let mut own = None;
        for id in self.terminal_service.list_sessions() {
            let Some(pid) = self
                .terminal_service
                .get_session(&id)
                .and_then(|session| session.pid())
            else {
                continue;
            };
            let Some(meta) = recorded.get(&id) else {
                continue;
            };
            panes.push(pid);
            if principal
                == Some(ferryx_vault::session_principal(Some(&meta.workspace_id), &id).as_str())
            {
                own = Some(pid);
            }
        }
        drop(recorded);
        if let Some(own) = own {
            return if within(vec![own]) {
                PeerStanding::Open
            } else {
                PeerStanding::Foreign
            };
        }
        if within(panes) {
            return PeerStanding::Open;
        }
        // Spawned by this daemon but not recorded yet, while a vault-off spawn is under way.
        if self.barred_spawns.load(Ordering::SeqCst) > 0 {
            let daemon = PaneSet {
                pids: HashSet::from([std::process::id()]),
                ..PaneSet::default()
            };
            if supervisor_peer::refusal(origin, &daemon, &table).is_some() {
                return PeerStanding::Barred;
            }
        }
        // A detached pane process: on Windows it stays in its pane's job; elsewhere it gave up
        // the terminal it had.
        #[cfg(windows)]
        let detached = {
            use super::supervisor_peer_win::WinProcTable as _;
            table.in_pane_job(peer) != Ok(false)
        };
        #[cfg(not(windows))]
        let detached = table.info(peer.pid).map_or(true, |info| info.tty.is_none());
        if detached {
            PeerStanding::Detached
        } else {
            PeerStanding::Open
        }
    }
}
