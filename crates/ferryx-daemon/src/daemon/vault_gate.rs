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
                        supervisor_peer::inside(origin, &PaneSet::of([pid], &table), &table)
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

    /// Where `origin` stands, for the vault and for the daemon's own pane gates, from the panes as
    /// they are now. Judged from the connection's kernel-verified process, never from a terminal it
    /// has or a name it gives. Only positive evidence that it came from a vault-off pane makes it
    /// [`PeerStanding::Barred`] (B1, M1): it runs in one, it carries the [`PaneMark`] of one, or it
    /// runs below a pane child the daemon is spawning for a vault-off pane and has not recorded
    /// yet.
    /// Every other process is the owner's (his app, shells, CLI, ssh logins, a daemon he started
    /// directly, the hub's children, a `tmux` or `nohup` shell from a vault-on pane), including
    /// one the daemon cannot read. Blocking.
    ///
    /// [`PaneMark`]: supervisor_peer::PaneMark
    pub fn standing(&self, origin: PeerOrigin, principal: Option<&str>) -> PeerStanding {
        use PeerStanding::{Barred, Detached, Foreign, Open};
        let PeerOrigin::Process(peer) = origin else {
            return Detached;
        };
        #[cfg(windows)]
        let Some(table) = super::supervisor_peer_win::sys::SystemWinProcs::snapshot() else {
            return Detached;
        };
        #[cfg(not(windows))]
        let table = supervisor_peer::SystemProcs;

        let within = |pids: Vec<u32>| {
            !pids.is_empty() && supervisor_peer::inside(origin, &PaneSet::of(pids, &table), &table)
        };
        // An unreadable marker proves nothing; the cgroup (Linux) and job (Windows) marks do not
        // depend on it.
        let records = self.launch_profiles.barred_records().unwrap_or_default();
        let alive = |(pid, started): &(u32, Option<u64>)| {
            started.is_some() && ferryx_foundation::util::process_start_time(*pid) == *started
        };
        let barred: Vec<u32> = records
            .iter()
            .filter(|record| alive(record))
            .map(|(pid, _)| *pid)
            .collect();
        if within(barred.clone()) {
            return Barred;
        }
        // A process that left a vault-off pane (C1-11, B2-3), by the mark it took there. Windows:
        // it is in the job of a recorded vault-off pane, running or exited.
        #[cfg(windows)]
        super::supervisor_peer_win::sys::open_recorded_jobs(
            &self.launch_profiles.barred_job_names(),
        );
        #[cfg(windows)]
        let membership = table.pane_job_of(peer);
        #[cfg(windows)]
        let left = {
            use super::supervisor_peer_win::sys::JobMembership;
            match &membership {
                Ok(JobMembership::Pane(pane)) => barred.contains(pane),
                Ok(JobMembership::ExitedPane(Some(pane))) => {
                    records.iter().any(|(pid, _)| pid == pane)
                }
                _ => false,
            }
        };
        #[cfg(not(windows))]
        let left = left_by_mark(supervisor_peer::pane_mark(peer.pid), &records);
        if left {
            return Barred;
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
            return if within(vec![own]) { Open } else { Foreign };
        }
        if within(panes) {
            return Open;
        }
        // The pane being spawned on a vault-off pane's behalf, before it is recorded, and what it
        // starts (B2-4): on Windows a process in the pane job of no recorded pane; elsewhere a
        // process below a session leader the daemon started and has not recorded. The daemon's
        // own helpers (the hub's headless model call, its MCP tools, the remote desktop bridge)
        // run in the daemon's session and in no pane job, so they keep their requests.
        if self.barred_spawns.load(Ordering::SeqCst) > 0 {
            #[cfg(windows)]
            let spawning = match &membership {
                Ok(super::supervisor_peer_win::sys::JobMembership::Pane(pane)) => {
                    !recorded_panes.contains(pane)
                }
                _ => false,
            };
            #[cfg(not(windows))]
            let spawning = supervisor_peer::below_unrecorded_session(
                peer.pid,
                std::process::id(),
                &recorded_panes,
                &table,
            );
            if spawning {
                return Barred;
            }
        }
        // Outside every pane: a process with a terminal of its own is the owner at it (Windows:
        // in no pane job); any other one, and a vault-on pane's leaver, is asked for.
        #[cfg(windows)]
        let terminal = membership == Ok(super::supervisor_peer_win::sys::JobMembership::Outside);
        #[cfg(not(windows))]
        let terminal = table.info(peer.pid).is_ok_and(|info| info.tty.is_some());
        if terminal {
            Open
        } else {
            Detached
        }
    }
}

/// Whether a process with `mark` left a vault-off pane, from the vault-off panes' `records` (pane
/// child pid and start time). Linux: its cgroup is a vault-off pane's. macOS: the process
/// responsible for it is a recorded vault-off pane child, still running, or exited with its pid not
/// taken by another process since.
#[cfg(not(windows))]
pub fn left_by_mark(mark: supervisor_peer::PaneMark, records: &[(u32, Option<u64>)]) -> bool {
    match mark {
        supervisor_peer::PaneMark::VaultOffCgroup => true,
        supervisor_peer::PaneMark::Responsible(pane) => {
            records.iter().any(|(recorded, started)| {
                *recorded == pane
                    && started.is_some()
                    && ferryx_foundation::util::process_start_time(pane)
                        .is_none_or(|now| Some(now) == *started)
            })
        }
        supervisor_peer::PaneMark::None => false,
    }
}
