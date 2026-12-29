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

/// `own` and every pane spawned below it, directly or through its children, from each pane's
/// spawn parent.
pub fn pane_and_descendants<'a>(
    own: &str,
    parents: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> HashSet<String> {
    let parents: Vec<(&str, &str)> = parents.into_iter().collect();
    let mut scope = HashSet::from([own.to_string()]);
    loop {
        let before = scope.len();
        for (child, parent) in &parents {
            if scope.contains(*parent) {
                scope.insert((*child).to_string());
            }
        }
        if scope.len() == before {
            return scope;
        }
    }
}

impl DaemonVaultGate {
    /// The panes a caller in a vault-off pane may reach: the one pane its process runs in and the
    /// panes spawned below it. `None` when the daemon cannot tell which vault-off pane that is (the
    /// process cannot be read, or it sits in none or in more than one), which refuses. Judged from
    /// the connection's kernel-verified process, never from anything the request names. Blocking.
    pub fn barred_scope(&self, origin: PeerOrigin) -> Option<HashSet<String>> {
        if !matches!(origin, PeerOrigin::Process(_)) {
            return None;
        }
        #[cfg(windows)]
        let table = super::supervisor_peer_win::sys::SystemWinProcs::snapshot()?;
        #[cfg(not(windows))]
        let table = supervisor_peer::SystemProcs;
        // A process that cannot be read, or whose pid was reused, is placed in no pane.
        if supervisor_peer::refusal(origin, &PaneSet::default(), &table).is_some() {
            return None;
        }
        let mut inside = self
            .terminal_service
            .list_sessions()
            .into_iter()
            .filter(|id| self.launch_profiles.is_barred(id))
            .filter(|id| {
                self.terminal_service
                    .get_session(id)
                    .and_then(|session| session.pid())
                    .is_some_and(|pid| {
                        supervisor_peer::refusal(origin, &PaneSet::of([pid], &table), &table)
                            .is_some()
                    })
            });
        let (Some(own), None) = (inside.next(), inside.next()) else {
            return None;
        };
        let recorded = self.session_metadata.read();
        Some(pane_and_descendants(
            &own,
            recorded.iter().filter_map(|(id, meta)| {
                Some((id.as_str(), meta.lineage.as_ref()?.parent.as_str()))
            }),
        ))
    }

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
        if within(barred.clone()) {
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
        // The recorded panes whose vault is on.
        #[cfg(windows)]
        let vault_on: HashSet<u32> = panes
            .iter()
            .copied()
            .filter(|pid| !barred.contains(pid))
            .collect();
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
        #[cfg(windows)]
        let membership = table.pane_job_of(peer);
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
        let detached = membership != Ok(super::supervisor_peer_win::sys::JobMembership::Outside);
        #[cfg(not(windows))]
        let detached = table.info(peer.pid).map_or(true, |info| info.tty.is_none());
        if !detached {
            return PeerStanding::Open;
        }
        // A pane's descendant that left its pane (C1-11): on Windows it is still in its pane's
        // job; elsewhere the kernel still ties it to this daemon, while its parent chain no
        // longer reaches the daemon (it was reparented when it left). It is held to what a
        // vault-off pane may do, unless (Windows, where the job names the pane) the pane it left
        // is a recorded one whose vault is on. What the daemon itself starts and still parents
        // (the hub's headless model call and its MCP tools, helper commands), the owner's app,
        // a vault-on pane's leaver and other processes stay Detached and are asked for.
        #[cfg(windows)]
        let left_a_pane = !matches!(
            membership,
            Ok(super::supervisor_peer_win::sys::JobMembership::Pane(pane)) if vault_on.contains(&pane)
        );
        #[cfg(not(windows))]
        let left_a_pane = supervisor_peer::spawned_by_this_daemon(peer.pid)
            && supervisor_peer::descends_from(peer.pid, std::process::id(), &table) != Some(true);
        if left_a_pane {
            PeerStanding::Barred
        } else {
            PeerStanding::Detached
        }
    }
}
