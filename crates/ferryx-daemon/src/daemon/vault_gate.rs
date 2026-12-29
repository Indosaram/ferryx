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
    /// The vault-off pane a caller runs in, and the panes it may reach: that pane and the panes
    /// spawned below it. `None` when the daemon cannot tell which vault-off pane that is (the
    /// process cannot be read, or it sits in none or in more than one), which refuses. Judged from
    /// the connection's kernel-verified process, never from anything the request names. Blocking.
    pub fn barred_scope(&self, origin: PeerOrigin) -> Option<(String, HashSet<String>)> {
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
        let scope = pane_and_descendants(
            &own,
            recorded.iter().filter_map(|(id, meta)| {
                Some((id.as_str(), meta.lineage.as_ref()?.parent.as_str()))
            }),
        );
        Some((own, scope))
    }

    /// Where `origin` stands for the vault, from the panes as they are now. Blocking.
    pub fn standing(&self, origin: PeerOrigin, principal: Option<&str>) -> PeerStanding {
        self.placement(origin, principal).vault()
    }

    /// Where `origin` stands, for the vault and for the daemon's own pane gates, from the panes as
    /// they are now. Judged from the connection's kernel-verified process, never from a terminal
    /// it has or a name it gives. Blocking.
    pub fn placement(&self, origin: PeerOrigin, principal: Option<&str>) -> Placement {
        use PeerStanding::{Barred, Detached, Foreign, Open};
        let PeerOrigin::Process(peer) = origin else {
            return Placement::Standing(Detached);
        };
        #[cfg(windows)]
        let Some(table) = super::supervisor_peer_win::sys::SystemWinProcs::snapshot() else {
            return Placement::Standing(Barred);
        };
        #[cfg(not(windows))]
        let table = supervisor_peer::SystemProcs;

        let within = |pids: Vec<u32>| {
            !pids.is_empty()
                && supervisor_peer::refusal(origin, &PaneSet::of(pids, &table), &table).is_some()
        };
        let Ok(barred) = self.launch_profiles.barred_pids() else {
            return Placement::Standing(Barred);
        };
        if within(barred.clone()) {
            return Placement::Standing(Barred);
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
        let recorded_panes: HashSet<u32> = panes.iter().copied().collect();
        if let Some(own) = own {
            return Placement::Standing(if within(vec![own]) { Open } else { Foreign });
        }
        if within(panes) {
            return Placement::Standing(Open);
        }
        #[cfg(windows)]
        let membership = table.pane_job_of(peer);
        // The pane being spawned on a vault-off pane's behalf, before it is recorded, and what it
        // starts (B2-4): on Windows a process in the pane job of no recorded pane; elsewhere a
        // process below a session leader the daemon started and has not recorded. The daemon's
        // own helpers (the hub's headless model call, its MCP tools, the remote desktop bridge)
        // run in the daemon's session and in no pane job, so they keep their requests.
        if self.barred_spawns.load(Ordering::SeqCst) > 0 {
            #[cfg(windows)]
            let spawning = match &membership {
                Ok(super::supervisor_peer_win::sys::JobMembership::Outside) => false,
                Ok(super::supervisor_peer_win::sys::JobMembership::Pane(pane)) => {
                    !recorded_panes.contains(pane)
                }
                Ok(super::supervisor_peer_win::sys::JobMembership::UnknownPane) | Err(_) => true,
            };
            #[cfg(not(windows))]
            let spawning = supervisor_peer::below_unrecorded_session(
                peer.pid,
                std::process::id(),
                &recorded_panes,
                &table,
            );
            if spawning {
                return Placement::Standing(Barred);
            }
        }
        // A pane's descendant that left its pane (C1-11): on Windows it is still in its pane's
        // job, which names the pane: it is held to what a vault-off pane may do unless that pane
        // is a recorded one whose vault is on, whose leaver is asked for.
        #[cfg(windows)]
        {
            use super::supervisor_peer_win::sys::JobMembership;
            let vault_on: HashSet<u32> = recorded_panes
                .iter()
                .copied()
                .filter(|pid| !barred.contains(pid))
                .collect();
            return Placement::Standing(match membership {
                Ok(JobMembership::Outside) => Open,
                Ok(JobMembership::Pane(pane)) if vault_on.contains(&pane) => Detached,
                _ => Barred,
            });
        }
        // Elsewhere the kernel's record of where the process comes from decides (B2-3), never its
        // terminal: a pane's descendant can take a new one.
        #[cfg(not(windows))]
        {
            let terminal = table.info(peer.pid).is_ok_and(|info| info.tty.is_some());
            let parented =
                supervisor_peer::descends_from(peer.pid, std::process::id(), &table) == Some(true);
            Placement::from_kinship(supervisor_peer::kinship(peer.pid), parented, terminal)
        }
    }
}

/// Where a connection's process stands: its [`PeerStanding`] for the vault, or a process the
/// daemon cannot place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Standing(PeerStanding),
    /// Outside every pane, and the daemon cannot tell whether it left one (it shares the record
    /// of a daemon started from a shell or by another program): the vault asks the owner for
    /// whatever it wants, and the daemon serves it only what a vault-off pane may have.
    Unplaced,
}

impl Placement {
    /// A process outside every pane and every pane being spawned, from its [`Kinship`] to the
    /// daemon, whether the daemon still parents it, and whether it has a terminal.
    ///
    /// [`Kinship`]: supervisor_peer::Kinship
    pub fn from_kinship(kinship: supervisor_peer::Kinship, parented: bool, terminal: bool) -> Self {
        use supervisor_peer::Kinship;
        match kinship {
            // Not started below this daemon: the owner's app, a terminal of his, an ssh login.
            Kinship::Separate if terminal => Placement::Standing(PeerStanding::Open),
            Kinship::Separate => Placement::Standing(PeerStanding::Detached),
            // Started by the daemon and still its child: the hub's helpers, asked for.
            _ if parented => Placement::Standing(PeerStanding::Detached),
            // Below the daemon but reparented away: it left a pane, which one is not known.
            Kinship::Descendant => Placement::Standing(PeerStanding::Barred),
            Kinship::Unknown => Placement::Unplaced,
        }
    }

    /// What the vault's peer gate is told: an unplaced process is asked for.
    pub fn vault(self) -> PeerStanding {
        match self {
            Placement::Standing(standing) => standing,
            Placement::Unplaced => PeerStanding::Detached,
        }
    }

    /// Whether the daemon serves this process only what a vault-off pane may have.
    pub fn restricted(self) -> bool {
        matches!(
            self,
            Placement::Standing(PeerStanding::Barred) | Placement::Unplaced
        )
    }
}
