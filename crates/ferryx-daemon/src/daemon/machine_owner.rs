//! Routed machine inventory keeps the predecessor's target authoritative.
use crate::daemon::{
    protocol::{DaemonRequest, DaemonResponse},
    session_service::DaemonSessionService,
};
use crate::{
    remote::machine_protocol::{Completeness, SessionDetail, Sessions},
    scoped_contracts::Epoch,
};
use std::sync::Arc;

/// The wire code stays exactly `MACHINE_SERVICE_UNAVAILABLE` (callers match it), but the
/// reason the blocking worker never answered - a panic or a cancelled task - is logged here
/// instead of being dropped, so the daemon log says why the machine service was unavailable.
fn machine_service_join_failed(error: impl std::fmt::Display) -> String {
    tracing::warn!(%error, "machine service worker did not complete");
    "MACHINE_SERVICE_UNAVAILABLE".into()
}

impl DaemonSessionService {
    pub async fn machine_only_async(self: &Arc<Self>, id: &str) -> Result<bool, String> {
        let service = self.clone();
        let id = id.to_owned();
        ferryx_foundation::task::spawn_blocking(move || service.machine_only(&id))
            .await
            .map_err(machine_service_join_failed)
    }

    pub(crate) async fn legacy_peer_machine_detail(
        peer: &crate::daemon::proxy::LegacyPeer,
        id: &str,
    ) -> Result<SessionDetail, String> {
        let response = peer
            .send_request(&DaemonRequest::MachineSessionDetail {
                session_id: id.into(),
            })
            .await
            .map_err(|_| "HOST_UNAVAILABLE".to_owned())?;
        match response {
            DaemonResponse::MachineSessionDetailOk { detail } => {
                let target = match &detail {
                    SessionDetail::Running { session } | SessionDetail::Exited { session, .. } => {
                        &session.target
                    }
                    SessionDetail::Expired { target } => target,
                };
                if target.session_id != id {
                    return Err("SESSION_OWNERSHIP_CHANGED".into());
                }
                Ok(detail)
            }
            DaemonResponse::Error { message, .. } if message == "SESSION_NOT_FOUND" => Err(message),
            DaemonResponse::Error { message, .. } if message == "HOST_UNAVAILABLE" => Err(message),
            _ => Err("MACHINE_OWNER_UNSUPPORTED".into()),
        }
    }

    pub async fn machine_detail_routed(
        self: &Arc<Self>,
        id: &str,
        epoch: Epoch,
    ) -> Result<SessionDetail, String> {
        if let Some(peer) = self.session_router.find_legacy_peer_for_session(id) {
            return Self::legacy_peer_machine_detail(&peer, id).await;
        }
        if self.replaced_session(id).is_some() {
            return Err("SESSION_NOT_FOUND".into());
        }
        let service = self.clone();
        let id = id.to_owned();
        ferryx_foundation::blocking::run_blocking(move || {
            if let Ok(catalog) = service.workspace_service.catalog() {
                if let Some(session) = service.processless_session(&id, epoch, &catalog) {
                    return Ok(Ok(SessionDetail::Running { session }));
                }
            }
            Ok(service
                .machine_detail(&id, epoch)
                .and_then(|detail| service.judged_exit(detail))
                .map(|detail| service.tell_may_return(detail)))
        })
        .await
        .map_err(machine_service_join_failed)?
    }

    /// Routed lookup restricted to machine-journal-owned sessions on this daemon (no
    /// `desktop_gui_detail` fallback). Used by agent-state ingress so desktop GUI panes stay local
    /// and retain process-walk ownership proof.
    pub(crate) async fn machine_journal_detail_routed(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<SessionDetail, String> {
        if let Some(peer) = self.session_router.find_legacy_peer_for_session(id) {
            return Self::legacy_peer_machine_detail(&peer, id).await;
        }
        let service = self.clone();
        let id = id.to_owned();
        ferryx_foundation::blocking::run_blocking(move || Ok(service.machine_journal_detail(&id)))
            .await
            .map_err(machine_service_join_failed)?
    }

    /// The workspace a live session belongs to, derived from its own path when nothing
    /// registered it. A rolling handover transfers only the PTY fd and a snapshot with a
    /// worktree path, so adopted sessions carry no workspace anywhere; the catalog is the
    /// authority for which repo root a path belongs to. Managed worktrees live under
    /// `<root>/<managed-dir>/<workspace>/<slug>` (`.ferryx-worktrees`, or the legacy
    /// `.orca-worktrees`), which also recovers the worktree identity.
    fn managed_worktree_for_path(
        workspace_id: &str,
        repo_root: &std::path::Path,
        cwd: &std::path::Path,
    ) -> Option<crate::worktree::model::WorktreeIdentity> {
        let root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let real_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let relative = real_cwd.strip_prefix(&root).ok()?;
        let parts: Vec<_> = relative.components().collect();
        if parts.len() >= 3 {
            let (first, second, third) = (parts[0], parts[1], parts[2]);
            if first
                .as_os_str()
                .to_str()
                .is_some_and(crate::worktree::naming::is_worktree_dir)
                && second.as_os_str() == workspace_id
            {
                return Some(crate::worktree::model::WorktreeIdentity {
                    ws_id: workspace_id.to_owned(),
                    slug: third.as_os_str().to_string_lossy().into_owned(),
                });
            }
        }
        None
    }

    fn derive_workspace_for_path(
        &self,
        cwd: &std::path::Path,
    ) -> Option<(String, Option<crate::worktree::model::WorktreeIdentity>)> {
        let catalog = self.workspace_service.catalog().ok()?;
        let real_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let linked_main_root = crate::worktree::manager::linked_worktree_main_repo_root(&real_cwd);
        let mut best: Option<(
            usize,
            String,
            Option<crate::worktree::model::WorktreeIdentity>,
        )> = None;
        for (workspace_id, row) in catalog.workspaces.iter() {
            let root =
                std::fs::canonicalize(&row.repo_root).unwrap_or_else(|_| row.repo_root.clone());
            if linked_main_root.as_deref() == Some(root.as_path()) {
                let verified = crate::worktree::WorktreeManager::try_new(root.clone())
                    .ok()
                    .and_then(|mgr| mgr.resolve_registered_worktree_ancestor(&real_cwd))
                    .is_some();
                if verified {
                    let score = root.as_os_str().len().saturating_add(1_000_000);
                    if best.as_ref().is_none_or(|(len, _, _)| score > *len) {
                        let worktree =
                            Self::managed_worktree_for_path(workspace_id, &root, &real_cwd);
                        best = Some((score, workspace_id.clone(), worktree));
                    }
                    continue;
                }
            }
            if !real_cwd.starts_with(&root) {
                continue;
            }
            let worktree = Self::managed_worktree_for_path(workspace_id, &root, &real_cwd);
            let depth = root.as_os_str().len();
            if best.as_ref().is_none_or(|(len, _, _)| depth > *len) {
                best = Some((depth, workspace_id.clone(), worktree));
            }
        }
        best.map(|(_, workspace_id, worktree)| (workspace_id, worktree))
    }

    /// The machine API answers about a session from `session_metadata`, which only the
    /// machine spawn paths write. Sessions this daemon owns but did not create that way
    /// (GUI-created local terminals, PTYs adopted by a rolling handover) have no entry, so
    /// every machine answer about them is SESSION_NOT_FOUND and every attach is
    /// SESSION_EXPIRED. Rebuild the missing entries from the live terminal service, deriving
    /// the workspace from the session's own path when nothing registered it, so machine
    /// clients can see and attach to what this daemon actually runs. A session whose path
    /// cannot be resolved is left alone rather than guessed at.
    pub(crate) fn reconcile_machine_session_metadata(&self) -> usize {
        let live = self.terminal_service.list_sessions();
        let mut added = 0;
        for session_id in live {
            if self.session_metadata.read().contains_key(&session_id) {
                continue;
            }
            let registered = self.session_router.workspace_for(&session_id);
            let (workspace_id, worktree, cwd, register_workspace) = match registered {
                Some((workspace_id, _ssh_store)) => {
                    let remote = crate::ssh::projects::is_remote(&workspace_id)
                        || workspace_id.starts_with("ssh:")
                        || workspace_id.contains("::");
                    if remote {
                        // A remote/ssh session's cwd lives on the remote host, so there is no
                        // local repo root to resolve against; take it from the remote descriptor
                        // so the inventory can describe the session the desktop is showing.
                        let Some(details) = self.terminal_service.remote().details(&session_id)
                        else {
                            continue;
                        };
                        let path = std::path::PathBuf::from(details.descriptor.config.project_path);
                        (workspace_id, None, path, false)
                    } else {
                        let Ok(catalog) = self.workspace_service.catalog() else {
                            continue;
                        };
                        let Some(row) = catalog.workspaces.get(&workspace_id) else {
                            continue;
                        };
                        let repo_root = row.repo_root.clone();
                        drop(catalog);
                        let actual_cwd =
                            self.terminal_service
                                .get_session(&session_id)
                                .and_then(|pty| {
                                    pty.worktree_path().or_else(|| {
                                        pty.pid().and_then(ferryx_foundation::util::process_cwd)
                                    })
                                });
                        let cwd = actual_cwd.unwrap_or_else(|| repo_root.clone());
                        let worktree =
                            Self::managed_worktree_for_path(&workspace_id, &repo_root, &cwd);
                        (workspace_id, worktree, cwd, false)
                    }
                }
                None => {
                    let Some(pty) = self.terminal_service.get_session(&session_id) else {
                        continue;
                    };
                    let path = pty.worktree_path().or_else(|| {
                        self.pane_records
                            .get(&session_id)
                            .is_some()
                            .then(|| pty.pid().and_then(ferryx_foundation::util::process_cwd))
                            .flatten()
                    });
                    let Some(path) = path else {
                        continue;
                    };
                    let Some((workspace_id, worktree)) = self.derive_workspace_for_path(&path)
                    else {
                        continue;
                    };
                    (workspace_id, worktree, path, true)
                }
            };
            // Remote/ssh sessions are projected from the remote runtime by
            // project_desktop_gui_session, so they belong in the inventory too: desktop parity
            // means every session the desktop shows is describable and attachable here.
            let meta = crate::daemon::session_service::StoredSessionMeta {
                created_at_unix_ms: None,
                lineage: None,
                continuity_not_saved: false,
                spawned_agent: None,
                client_request_id: format!("adopted:{session_id}"),
                machine_session: None,
                workspace_id: workspace_id.clone(),
                worktree: worktree.clone(),
                cwd: cwd.clone(),
                provider_claim: None,
                spawn_fingerprint: crate::daemon::session_service::SpawnRequestFingerprint {
                    requested_session_id: Some(session_id.clone()),
                    workspace_id,
                    worktree,
                    cwd: Some(cwd.to_string_lossy().into_owned()),
                    cols: 0,
                    rows: 0,
                    shell: None,
                    provider_claim: None,
                    startup: None,
                },
                launch_profile: None,
                pane_name: None,
            };
            #[cfg(feature = "test-support")]
            {
                let probe = self.workspace_service.transaction_probe.read().clone();
                if let Some(probe) = probe {
                    probe("reconcileBeforeMetadataInsert");
                }
            }
            let mut metadata = self.session_metadata.write();
            let still_live = self.terminal_service.get_session(&session_id).is_some()
                || self
                    .terminal_service
                    .remote()
                    .details(&session_id)
                    .is_some()
                || self
                    .terminal_service
                    .list_sessions()
                    .iter()
                    .any(|id| id == &session_id);
            if metadata.contains_key(&session_id) || !still_live {
                continue;
            }
            if register_workspace && self.session_router.workspace_for(&session_id).is_none() {
                // Register the mapping so describe/projection agree with this entry.
                self.session_router
                    .register_workspace(&session_id, &meta.workspace_id, None);
            }
            metadata.insert(session_id, meta);
            added += 1;
        }
        added
    }

    pub async fn machine_sessions_routed(
        self: &Arc<Self>,
        epoch: Epoch,
    ) -> Result<Sessions, String> {
        let service = self.clone();
        let mut inventory = ferryx_foundation::blocking::run_blocking(move || {
            let _adopted = service.reconcile_machine_session_metadata();
            let records = service.workspace_service.journal.sessions();
            let revision = service.workspace_service.journal.session_revision();
            Ok((|| {
                let mut sessions = Vec::new();
                for record in records? {
                    let mut session = record.session;
                    if service
                        .session_router
                        .find_legacy_peer_for_session(&session.target.session_id)
                        .is_none()
                    {
                        let detail = service.machine_detail(&session.target.session_id, epoch)?;
                        // Not an end yet; a pane recovery has taken over is listed below.
                        let Ok(detail) = service.judged_exit(detail) else {
                            continue;
                        };
                        match detail {
                            SessionDetail::Running { session: current }
                            | SessionDetail::Exited {
                                session: current, ..
                            } => session = current,
                            SessionDetail::Expired { .. } => {
                                // A record whose PTY this daemon no longer runs must not be
                                // published: clients would attach to a dead id and get
                                // SESSION_EXPIRED. Keep it only while the PTY is live.
                                if service
                                    .terminal_service
                                    .get_session(&session.target.session_id)
                                    .is_none()
                                {
                                    continue;
                                }
                                session.running = false;
                            }
                        }
                    }
                    sessions.push(session);
                }

                let mut completeness = Completeness::Complete;
                let active_pty_ids = service.terminal_service.list_sessions();
                match service.workspace_service.catalog() {
                    Ok(catalog) => {
                        for session_id in active_pty_ids {
                            if sessions.iter().any(|s| s.target.session_id == session_id) {
                                continue;
                            }
                            match service.project_desktop_gui_session(&session_id, epoch, &catalog)
                            {
                                Ok(desktop_session) => sessions.push(desktop_session),
                                Err(err) if err == "MACHINE_SERVICE_UNAVAILABLE" => {
                                    completeness = Completeness::Partial;
                                }
                                Err(_) => {}
                            }
                        }
                        for session_id in service.processless_ids() {
                            if let Some(row) =
                                service.processless_session(&session_id, epoch, &catalog)
                            {
                                sessions.retain(|s| s.target.session_id != session_id);
                                sessions.push(row);
                            }
                        }
                    }
                    Err(_) => {
                        completeness = Completeness::Partial;
                    }
                }

                // Until the earlier panes have been looked at, an absent pane proves nothing. Nor
                // does one that ends while this daemon stops.
                if service.recovery_unplanned() || service.pane_records.is_stopping() {
                    completeness = Completeness::Partial;
                }

                sessions.retain(|session| service.shown_to_people(&session.target.session_id));
                service.label_inventory_sessions(&mut sessions);
                Ok::<_, String>(Sessions {
                    revision: revision?,
                    completeness,
                    sessions,
                    unavailable_workspace_ids: Vec::new(),
                })
            })())
        })
        .await
        .map_err(machine_service_join_failed)??;
        for session in &mut inventory.sessions {
            if self
                .session_router
                .find_legacy_peer_for_session(&session.target.session_id)
                .is_none()
            {
                continue;
            }
            match self
                .machine_detail_routed(&session.target.session_id, epoch)
                .await
            {
                Ok(
                    SessionDetail::Running { session: current }
                    | SessionDetail::Exited {
                        session: current, ..
                    },
                ) => *session = current,
                Ok(SessionDetail::Expired { .. }) => session.running = false,
                Err(_) => {
                    inventory.completeness = Completeness::Partial;
                    if !inventory
                        .unavailable_workspace_ids
                        .contains(&session.workspace_id)
                    {
                        inventory
                            .unavailable_workspace_ids
                            .push(session.workspace_id.clone());
                    }
                }
            }
        }
        Ok(inventory)
    }

    /// Add the sessions a predecessor still owns but never journaled here.
    ///
    /// A rolling handover leaves SSH sessions running in the predecessor, and their rows (agent,
    /// provider session, the predecessor's own epoch) exist only there: the successor's journal
    /// and PTY list never name them, so without this the remote client cannot see or open them.
    /// Only rows the predecessor currently routes are taken, so its stale journal rows stay out.
    /// A predecessor that cannot answer marks the inventory partial instead of failing it.
    pub(crate) async fn merge_legacy_peer_sessions(&self, inventory: &mut Sessions, token: &str) {
        for peer in self.session_router.legacy_peers() {
            match peer.machine_sessions_http(token).await {
                Ok(rows) => {
                    for row in rows.sessions {
                        let id = row.target.session_id.as_str();
                        let routed = self
                            .session_router
                            .find_legacy_peer_for_session(id)
                            .is_some_and(|owner| Arc::ptr_eq(&owner, &peer));
                        if routed && !inventory.sessions.iter().any(|s| s.target.session_id == id) {
                            inventory.sessions.push(row);
                        }
                    }
                }
                Err(_) => inventory.completeness = Completeness::Partial,
            }
        }
    }
}
