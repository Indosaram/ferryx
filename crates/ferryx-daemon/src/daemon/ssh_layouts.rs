//! Layout and view documents of `ssh:` workspaces.
//!
//! The target's daemon holds the one writable copy of both, under its own workspace id and naming
//! its own sessions. This daemon forwards reads and writes there and translates pane ids at that
//! boundary: its clients see the paired proxy ids, the target only ever sees its session ids.
//! The last layout the target answered with is kept in the local layout store, and the last view
//! in memory, so an unreachable target still shows them; a write is then refused as retryable and
//! the client keeps it pending. A target without the capability, or one this desktop has no link
//! to yet, leaves the document local as before.

use super::session_service::{DaemonSessionService, LayoutPutError, ViewPutError};
use crate::daemon::protocol::PaneContinuity;
use crate::paired_host::client::{
    ClientError, MachineClient, Operation, OperationRequest, OperationResult,
};
use crate::paired_host::service::PairedHostService;
use crate::remote::machine_protocol as m;
use ferryx_foundation::ipc_error::IpcError;
use futures_util::future::BoxFuture;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// What this daemon remembers about the targets it forwards documents to.
#[derive(Default)]
pub(super) struct SshDocuments {
    /// (paired host id, generation, `ssh:` workspace id) -> the target's workspace id.
    workspaces: HashMap<(String, u64, String), String>,
    /// `ssh:` workspace id -> the view the target last answered with.
    views: HashMap<String, m::WorkspaceView>,
}

/// The daemon that owns the documents of one `ssh:` workspace.
struct Target {
    service: PairedHostService,
    view: crate::paired_host::inventory::HostView,
    repo_root: String,
}

enum Forwarded<T> {
    /// The target cannot hold this document; this daemon keeps it.
    Local,
    Unreachable,
    Answer(T),
}

impl Target {
    async fn execute(&self, operation: Operation) -> Result<OperationResult, ClientError> {
        MachineClient::new()
            .execute(
                &self.service,
                OperationRequest {
                    host_id: self.view.host_id.clone(),
                    generation: self.view.generation,
                    operation,
                },
            )
            .await
            .map(|response| response.result)
    }

    fn failed<T>(&self, error: ClientError) -> Forwarded<T> {
        if error.code == "PAIRED_HOST_CAPABILITY_UNAVAILABLE" {
            return Forwarded::Local;
        }
        tracing::debug!(host_id = %self.view.host_id, code = %error.code, "SSH target did not answer a document request");
        Forwarded::Unreachable
    }
}

fn for_each_backend_id(pane: &mut m::SharedPane, visit: &mut impl FnMut(&mut String)) {
    match pane {
        m::SharedPane::Leaf {
            backend_session_id, ..
        } => {
            if !backend_session_id.is_empty() {
                visit(backend_session_id);
            }
        }
        m::SharedPane::Split { first, second, .. } => {
            for_each_backend_id(first, visit);
            for_each_backend_id(second, visit);
        }
    }
}

fn backend_ids(tabs: &mut [m::SharedTab]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for pane in tabs.iter_mut().filter_map(|tab| tab.pane_tree.as_mut()) {
        for_each_backend_id(pane, &mut |id| {
            ids.insert(id.clone());
        });
    }
    ids
}

fn rename_backend_ids(tabs: &mut [m::SharedTab], names: &HashMap<String, String>) {
    for pane in tabs.iter_mut().filter_map(|tab| tab.pane_tree.as_mut()) {
        for_each_backend_id(pane, &mut |id| {
            if let Some(name) = names.get(id) {
                id.clone_from(name);
            }
        });
    }
}

impl DaemonSessionService {
    async fn ssh_target(&self, workspace_id: &str) -> Option<Target> {
        if !crate::ssh::projects::is_remote(workspace_id) {
            return None;
        }
        let service = self.paired_hosts.lock().clone()?;
        let (store, workspace) = (self.ssh_store_path.clone(), workspace_id.to_owned());
        let (project, _) = ferryx_foundation::blocking::run_blocking(move || {
            crate::ssh::projects::resolve(&store, &workspace)
        })
        .await
        .ok()?;
        let view = service
            .list()
            .await
            .ok()?
            .into_iter()
            .find(|host| host.ssh_host_id.as_deref() == Some(project.host_id.as_str()))?;
        Some(Target {
            service,
            view,
            repo_root: project.repo_root,
        })
    }

    /// The target's own id for the project of `workspace_id`.
    async fn target_workspace(&self, target: &Target, workspace_id: &str) -> Forwarded<String> {
        let key = (
            target.view.host_id.clone(),
            target.view.generation.0,
            workspace_id.to_owned(),
        );
        if let Some(id) = self.ssh_documents.lock().workspaces.get(&key) {
            return Forwarded::Answer(id.clone());
        }
        let registered = crate::ssh::daemon_route::register_project(
            &target.service,
            &target.view,
            workspace_id,
            target.repo_root.clone(),
        )
        .await;
        match registered {
            Ok(id) => {
                self.ssh_documents.lock().workspaces.insert(key, id.clone());
                Forwarded::Answer(id)
            }
            Err(error) => target.failed(error),
        }
    }

    /// Paired proxy panes of the target, as target session id -> proxy id.
    async fn target_proxies(&self, target: &Target) -> HashMap<String, String> {
        let mut ids: HashSet<String> = self.session_metadata.read().keys().cloned().collect();
        let panes = self.paired_ssh_panes_path();
        match ferryx_foundation::blocking::run_blocking(move || {
            super::paired_ssh_panes::load(&panes).map_err(IpcError::internal)
        })
        .await
        {
            Ok(panes) => ids.extend(panes.into_keys()),
            Err(error) => {
                tracing::warn!(error = %error.message, "Could not read the SSH pane records");
            }
        }
        let paired = self.terminal_service.paired();
        ids.extend(paired.list());
        ids.into_iter()
            .filter_map(|id| {
                let descriptor = paired.descriptor(&id)?;
                (descriptor.host_id == target.view.host_id)
                    .then_some((descriptor.target.session_id, id))
            })
            .collect()
    }

    /// Rewrites `tabs` for the target: a proxy of one of its sessions becomes that session's id,
    /// and any other id of this daemon is blanked, which leaves a reader's own pane in place.
    async fn to_target_ids(&self, target: &Target, tabs: &mut [m::SharedTab]) {
        let mut names = HashMap::new();
        for id in backend_ids(tabs) {
            let current = self.current_pane_id(&id).await;
            if crate::terminal::paired_runtime::Runtime::owns(&current) {
                let name = self
                    .terminal_service
                    .paired()
                    .descriptor(&current)
                    .filter(|descriptor| descriptor.host_id == target.view.host_id)
                    .map(|descriptor| descriptor.target.session_id)
                    .unwrap_or_default();
                names.insert(id, name);
            } else if self.session_router.is_local_session(&current)
                || self
                    .session_router
                    .find_legacy_peer_for_session(&current)
                    .is_some()
            {
                names.insert(id, String::new());
            }
        }
        rename_backend_ids(tabs, &names);
    }

    /// Rewrites the target's session ids into this daemon's proxy ids, opening a proxy for a
    /// session another client created, and moving a pane whose session the target restored. An id
    /// the target does not run stays as the target names it.
    async fn to_proxy_ids(
        &self,
        target: &Target,
        remote_workspace: &str,
        workspace_id: &str,
        tabs: &mut [m::SharedTab],
    ) {
        let shown = backend_ids(tabs);
        if shown.is_empty() {
            return;
        }
        let mut names = self.target_proxies(target).await;
        if shown.iter().any(|id| !names.contains_key(id)) {
            let listed = target
                .execute(Operation::Sessions {
                    workspace_id: Some(remote_workspace.to_owned()),
                })
                .await;
            let rows = match listed {
                Ok(OperationResult::Sessions(sessions)) => sessions.sessions,
                Ok(_) => Vec::new(),
                Err(error) => {
                    tracing::debug!(code = %error.code, "SSH target did not list its sessions");
                    Vec::new()
                }
            };
            for row in rows {
                let session = &row.target.session_id;
                if !row.running || !shown.contains(session) || names.contains_key(session) {
                    continue;
                }
                let replaced = row
                    .continuity
                    .as_ref()
                    .and_then(|continuity: &PaneContinuity| continuity.recovered_from.as_ref())
                    .and_then(|lost| names.get(lost))
                    .cloned();
                let opened = match replaced {
                    Some(old) => Box::pin(self.rebind_paired_ssh_pane(&old, &row)).await,
                    None => self.open_target_pane(target, workspace_id, &row).await,
                };
                match opened {
                    Ok(id) => {
                        names.insert(row.target.session_id.clone(), id);
                    }
                    Err(error) => {
                        tracing::warn!(session_id = %row.target.session_id, error = %error.message, "Could not open a pane of an SSH target");
                    }
                }
            }
        }
        rename_backend_ids(tabs, &names);
    }

    /// A proxy pane for a target session this desktop did not create, recorded like one it did.
    async fn open_target_pane(
        &self,
        target: &Target,
        workspace_id: &str,
        session: &m::Session,
    ) -> Result<String, IpcError> {
        self.ensure_agent_sink();
        let paired = self.terminal_service.paired();
        let (id, _) = paired
            .get_or_rearm(
                crate::terminal::paired_daemon::Descriptor {
                    host_id: target.view.host_id.clone(),
                    generation: target.view.generation,
                    target: session.target.clone(),
                    after_sequence: None,
                },
                self.terminal_service.output_hub().clone(),
                target.service.clone(),
                Some((session.cols, session.rows)),
            )
            .map_err(|error| IpcError::internal(error.code))?;
        if let Err(error) = paired.persist_descriptors().await {
            self.abandon_ssh_proxy(&id).await;
            return Err(IpcError::internal(error));
        }
        let (panes, pane, workspace) = (
            self.paired_ssh_panes_path(),
            id.clone(),
            workspace_id.to_owned(),
        );
        ferryx_foundation::blocking::run_blocking(move || {
            super::paired_ssh_panes::insert(&panes, &pane, &workspace).map_err(IpcError::internal)
        })
        .await?;
        self.session_router.register_workspace(
            &id,
            workspace_id,
            Some(self.ssh_store_path.clone()),
        );
        self.record_desktop_geometry(&id, session.cols, session.rows);
        Ok(id)
    }

    /// Turns a document the target answered with into the local one and keeps it for when the
    /// target is unreachable. A target that never had one is first seeded from the local
    /// document; its compare-and-set on revision 0 makes that happen once.
    async fn adopt_layout(
        &self,
        target: &Target,
        workspace_id: &str,
        remote_workspace: &str,
        mut layout: m::SharedLayout,
    ) -> m::SharedLayout {
        if layout.revision == 0 {
            let local = self.layout_for(workspace_id, layout.worktree_key.as_deref());
            if local.revision > 0 && !local.tabs.is_empty() {
                let mut tabs = local.tabs.clone();
                self.to_target_ids(target, &mut tabs).await;
                let seeded = target
                    .execute(Operation::LayoutPut {
                        workspace_id: remote_workspace.to_owned(),
                        worktree_key: layout.worktree_key.clone(),
                        base_revision: 0,
                        tabs,
                    })
                    .await;
                match seeded {
                    Ok(
                        OperationResult::Layout(stored) | OperationResult::LayoutConflict(stored),
                    ) => layout = stored,
                    // The local document stays until the target takes it.
                    _ => return local,
                }
            }
        }
        layout.workspace_id = workspace_id.to_owned();
        self.to_proxy_ids(target, remote_workspace, workspace_id, &mut layout.tabs)
            .await;
        self.cache_layout(layout.clone()).await;
        layout
    }

    async fn forward_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        after_revision: Option<u64>,
    ) -> Forwarded<m::SharedLayout> {
        let Some(target) = self.ssh_target(workspace_id).await else {
            return Forwarded::Local;
        };
        let remote = match self.target_workspace(&target, workspace_id).await {
            Forwarded::Answer(remote) => remote,
            Forwarded::Local => return Forwarded::Local,
            Forwarded::Unreachable => return Forwarded::Unreachable,
        };
        match target
            .execute(Operation::LayoutGet {
                workspace_id: remote.clone(),
                worktree_key: worktree_key.map(str::to_owned),
                after_revision,
            })
            .await
        {
            Ok(OperationResult::Layout(mut layout)) => {
                // A target without worktree buckets echoes no key.
                layout.worktree_key = worktree_key.map(str::to_owned);
                Forwarded::Answer(
                    self.adopt_layout(&target, workspace_id, &remote, layout)
                        .await,
                )
            }
            Ok(_) => Forwarded::Unreachable,
            Err(error) => target.failed(error),
        }
    }

    /// The layout document a client reads now.
    pub async fn read_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> m::SharedLayout {
        match self.forward_layout(workspace_id, worktree_key, None).await {
            Forwarded::Answer(layout) => layout,
            Forwarded::Local | Forwarded::Unreachable => {
                self.layout_for(workspace_id, worktree_key)
            }
        }
    }

    /// The long-poll of [`Self::read_layout`]. With the target unreachable it parks on the last
    /// known document, so a client does not spin.
    pub async fn await_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        after_revision: u64,
        timeout: Duration,
    ) -> m::SharedLayout {
        match self
            .forward_layout(workspace_id, worktree_key, Some(after_revision))
            .await
        {
            Forwarded::Answer(layout) => layout,
            Forwarded::Local | Forwarded::Unreachable => {
                self.wait_layout_for(workspace_id, worktree_key, after_revision, timeout)
                    .await
            }
        }
    }

    pub async fn write_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        base_revision: u64,
        tabs: Vec<m::SharedTab>,
    ) -> Result<m::SharedLayout, LayoutPutError> {
        let Some(target) = self.ssh_target(workspace_id).await else {
            return self
                .put_layout_for(workspace_id, worktree_key, base_revision, tabs)
                .await;
        };
        let remote = match self.target_workspace(&target, workspace_id).await {
            Forwarded::Answer(remote) => remote,
            Forwarded::Local => {
                return self
                    .put_layout_for(workspace_id, worktree_key, base_revision, tabs)
                    .await
            }
            Forwarded::Unreachable => return Err(LayoutPutError::Unavailable),
        };
        let mut sent = tabs.clone();
        self.to_target_ids(&target, &mut sent).await;
        let written = target
            .execute(Operation::LayoutPut {
                workspace_id: remote.clone(),
                worktree_key: worktree_key.map(str::to_owned),
                base_revision,
                tabs: sent,
            })
            .await;
        let (mut layout, conflict) = match written {
            Ok(OperationResult::Layout(layout)) => (layout, false),
            Ok(OperationResult::LayoutConflict(layout)) => (layout, true),
            Ok(_) => return Err(LayoutPutError::Unavailable),
            Err(error) => {
                return match target.failed::<()>(error) {
                    Forwarded::Local => {
                        self.put_layout_for(workspace_id, worktree_key, base_revision, tabs)
                            .await
                    }
                    Forwarded::Unreachable | Forwarded::Answer(()) => {
                        Err(LayoutPutError::Unavailable)
                    }
                }
            }
        };
        layout.worktree_key = worktree_key.map(str::to_owned);
        let layout = self
            .adopt_layout(&target, workspace_id, &remote, layout)
            .await;
        if conflict {
            Err(LayoutPutError::Conflict(layout))
        } else {
            Ok(layout)
        }
    }

    fn remember_view(&self, workspace_id: &str, mut view: m::WorkspaceView) -> m::WorkspaceView {
        view.workspace_id = workspace_id.to_owned();
        self.ssh_documents
            .lock()
            .views
            .insert(workspace_id.to_owned(), view.clone());
        view
    }

    async fn forward_view(
        &self,
        workspace_id: &str,
        after_revision: Option<u64>,
    ) -> Forwarded<m::WorkspaceView> {
        let Some(target) = self.ssh_target(workspace_id).await else {
            return Forwarded::Local;
        };
        let remote = match self.target_workspace(&target, workspace_id).await {
            Forwarded::Answer(remote) => remote,
            Forwarded::Local => return Forwarded::Local,
            Forwarded::Unreachable => return Forwarded::Unreachable,
        };
        match target
            .execute(Operation::ViewGet {
                workspace_id: remote,
                after_revision,
            })
            .await
        {
            Ok(OperationResult::View(view)) => {
                Forwarded::Answer(self.remember_view(workspace_id, view))
            }
            Ok(_) => Forwarded::Unreachable,
            Err(error) => target.failed(error),
        }
    }

    async fn last_view(&self, workspace_id: &str) -> m::WorkspaceView {
        let remembered = self.ssh_documents.lock().views.get(workspace_id).cloned();
        match remembered {
            Some(view) => view,
            None => self.workspace_views.view(workspace_id).await,
        }
    }

    pub fn read_view<'a>(&'a self, workspace_id: &'a str) -> BoxFuture<'a, m::WorkspaceView> {
        Box::pin(async move {
            match self.forward_view(workspace_id, None).await {
                Forwarded::Answer(view) => view,
                Forwarded::Local => self.workspace_views.view(workspace_id).await,
                Forwarded::Unreachable => self.last_view(workspace_id).await,
            }
        })
    }

    pub fn await_view<'a>(
        &'a self,
        workspace_id: &'a str,
        after_revision: u64,
        timeout: Duration,
    ) -> BoxFuture<'a, m::WorkspaceView> {
        Box::pin(async move {
            match self.forward_view(workspace_id, Some(after_revision)).await {
                Forwarded::Answer(view) => view,
                Forwarded::Local => {
                    self.workspace_views
                        .wait_view(workspace_id, after_revision, timeout)
                        .await
                }
                Forwarded::Unreachable => {
                    let last = self.last_view(workspace_id).await;
                    if last.revision != after_revision {
                        return last;
                    }
                    // Nothing new can arrive from the target: park until the local document
                    // moves or the poll times out.
                    let local = self.workspace_views.view(workspace_id).await;
                    self.workspace_views
                        .wait_view(workspace_id, local.revision, timeout)
                        .await;
                    last
                }
            }
        })
    }

    pub fn write_view<'a>(
        &'a self,
        workspace_id: &'a str,
        base_revision: u64,
        worktree_order: Option<Vec<String>>,
        read: Vec<m::PaneMarkRead>,
    ) -> BoxFuture<'a, Result<m::WorkspaceView, ViewPutError>> {
        Box::pin(async move {
            let local = |order, read| {
                self.workspace_views
                    .put(workspace_id, base_revision, order, read)
            };
            let Some(target) = self.ssh_target(workspace_id).await else {
                return local(worktree_order, read).await;
            };
            if !m::validate_workspace_view_put(worktree_order.as_deref(), &read) {
                return Err(ViewPutError::Invalid);
            }
            let remote = match self.target_workspace(&target, workspace_id).await {
                Forwarded::Answer(remote) => remote,
                Forwarded::Local => return local(worktree_order, read).await,
                Forwarded::Unreachable => return Err(ViewPutError::Unavailable),
            };
            let ordered = worktree_order.is_some();
            let written = target
                .execute(Operation::ViewPut {
                    workspace_id: remote,
                    base_revision,
                    worktree_order: worktree_order.clone(),
                    read: read.clone(),
                })
                .await;
            match written {
                Ok(OperationResult::View(view)) => Ok(self.remember_view(workspace_id, view)),
                Ok(OperationResult::ViewConflict(view)) => {
                    let view = self.remember_view(workspace_id, view);
                    // Both refusals are a 409; only a hub-owned order is answered without one.
                    if ordered && view.worktree_order.is_none() {
                        Err(ViewPutError::HubOwnsOrder(view))
                    } else {
                        Err(ViewPutError::Conflict(view))
                    }
                }
                Ok(_) => Err(ViewPutError::Unavailable),
                Err(error) => match target.failed::<()>(error) {
                    Forwarded::Local => local(worktree_order, read).await,
                    Forwarded::Unreachable | Forwarded::Answer(()) => {
                        Err(ViewPutError::Unavailable)
                    }
                },
            }
        })
    }
}
