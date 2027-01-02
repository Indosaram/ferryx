//! Layout and view documents of `ssh:` workspaces.
//!
//! The target's daemon holds the one writable copy of both, under its own workspace id and naming
//! its own sessions. This daemon forwards reads and writes there and translates pane ids at that
//! boundary: its clients see the paired proxy ids, the target only ever sees its session ids.
//! The last layout the target answered with is kept in the local layout store, and the last view
//! in memory, so an unreachable target still shows them; a write is then refused as retryable and
//! the client keeps it pending. A target without the capability leaves the document local.
//!
//! While this desktop has no link to the target yet, what the target holds is unknown: every read,
//! poll and write is answered so, never with the copy kept here. A document carries no identity
//! beside its revision, so on first contact the copy kept here is compared with the target's own
//! (`adopt_layout`): two different documents never share a revision once clients can write.
//!
//! A target that said it has no Ferryx is no owner, so its documents are kept here: see
//! `plain_ssh_targets`.

use super::plain_ssh_targets::{
    plain_connection, plain_host_key, plain_layout_key, plain_view_key, LinkAnswer, SshProbes,
    UnlinkedHost,
};
use super::session_service::{DaemonSessionService, LayoutPutError, ViewPutError};
use crate::daemon::protocol::{PaneContinuity, PaneContinuityState};
use crate::paired_host::client::{
    ClientError, MachineClient, Operation, OperationRequest, OperationResult,
};
use crate::paired_host::inventory::{reaches_by_ssh, HostView};
use crate::paired_host::service::PairedHostService;
use crate::remote::machine_protocol as m;
use ferryx_foundation::ipc_error::IpcError;
use ferryx_remote_gateway::machine_backend::{
    MachineSpawnFailure, WorkspacePane, MAX_LAYOUT_BUCKETS,
};
use futures_util::future::BoxFuture;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// The leaf id a client reads for a target session that has no pane here yet. It is deliberately
/// no session id of this daemon: input and close find nothing under it.
const PENDING_PREFIX: &str = "ssh-pending:";
/// How often a parked read looks again while its document holds a leaf that is restoring or not
/// listed yet. The target's layout revision does not move when the process starts, and it sends
/// this daemon no session events. A failed or interrupted leaf waits for the long poll instead.
const PENDING_RECHECK: Duration = Duration::from_secs(1);

/// How long a view kept here may still be what a client holds after its target answered: longer than
/// a poll stays parked.
const VIEW_CONTACT_GRACE: Duration = Duration::from_secs(30);
/// One layout document: the `ssh:` workspace and the worktree bucket.
type DocumentKey = (String, Option<String>);

fn document_key(workspace_id: &str, worktree_key: Option<&str>) -> DocumentKey {
    (workspace_id.to_owned(), worktree_key.map(str::to_owned))
}

/// A target session a served document shows but that has no pane here yet.
#[derive(Clone)]
pub(super) struct PendingPane {
    pub(super) workspace_id: String,
    pub(super) cwd: String,
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) continuity: Option<PaneContinuity>,
    target: Option<m::RemoteTerminalTarget>,
    /// The worktree documents of the workspace that show this leaf.
    documents: HashSet<Option<String>>,
}

impl PendingPane {
    /// Whether the target may start it without being asked.
    fn unsettled(&self) -> bool {
        !matches!(
            self.continuity.as_ref().map(|continuity| continuity.state),
            Some(PaneContinuityState::Failed | PaneContinuityState::Interrupted)
        )
    }
}

/// Host ids are URLs, so the host's length, not a separator, ends it.
pub(super) fn pending_id(host_id: &str, session_id: &str) -> String {
    format!("{PENDING_PREFIX}{}:{host_id}{session_id}", host_id.len())
}

fn pending_parts(id: &str) -> Option<(&str, &str)> {
    let (length, rest) = id.strip_prefix(PENDING_PREFIX)?.split_once(':')?;
    rest.split_at_checked(length.parse().ok()?)
}

/// Current paired-host binding and target repo metadata for one `ssh:` workspace.
struct WorkspaceLink {
    host_id: String,
    generation: u64,
    repo_root: String,
    platform: crate::ssh::runtime::RemotePlatform,
}

/// What this daemon remembers about the targets it forwards documents to.
#[derive(Default)]
pub(super) struct SshDocuments {
    /// (paired host id, generation, `ssh:` workspace id) -> the target's workspace id.
    workspaces: HashMap<(String, u64, String), String>,
    /// `ssh:` workspace id -> its current linked host, generation, and target repo metadata.
    workspace_links: HashMap<String, WorkspaceLink>,
    /// `ssh:` workspace id -> `(target wire worktree key, desktop worktree key)` in recency order.
    wire_worktree_keys: HashMap<String, Vec<(String, String)>>,
    /// Documents whose copy kept here was compared with the target's: (paired host id, generation,
    /// the target's workspace id, document).
    compared: HashSet<(String, u64, String, DocumentKey)>,
    /// `ssh:` workspace id -> the view the target last answered with.
    views: HashMap<String, m::WorkspaceView>,
    /// Pending leaf id -> what the target last said about its session.
    pub(super) pending: HashMap<String, PendingPane>,
    /// One re-check at a time per document; holds when the last one finished.
    checks: HashMap<DocumentKey, Arc<tokio::sync::Mutex<Option<Instant>>>>,
    recheck: Option<Duration>,
    /// The SSH hosts that are not linked.
    pub(super) probing: SshProbes,
    /// `ssh:` workspace id -> when a target first answered whose view shares its revision with the
    /// different one kept here.
    view_contacts: HashMap<String, Instant>,
}

impl SshDocuments {
    /// Drops the leaves a document of `workspace_id` no longer shows. A leaf another worktree
    /// document still shows stays.
    fn prune(&mut self, key: &DocumentKey, shown: &HashSet<String>) {
        self.pending.retain(|id, pane| {
            if pane.workspace_id == key.0 && !shown.contains(id) {
                pane.documents.remove(&key.1);
            }
            !pane.documents.is_empty()
        });
    }

    fn link_workspace(
        &mut self,
        workspace_id: &str,
        host_id: &str,
        generation: u64,
        repo_root: &str,
        platform: crate::ssh::runtime::RemotePlatform,
    ) {
        let link_changed = self
            .workspace_links
            .get(workspace_id)
            .is_some_and(|link| link.host_id != host_id || link.generation != generation);
        if link_changed {
            self.workspaces
                .retain(|(entry_host, entry_gen, ssh_ws), _| {
                    ssh_ws != workspace_id || (entry_host == host_id && *entry_gen == generation)
                });
            self.wire_worktree_keys.remove(workspace_id);
        }
        self.workspace_links.insert(
            workspace_id.to_owned(),
            WorkspaceLink {
                host_id: host_id.to_owned(),
                generation,
                repo_root: repo_root.to_owned(),
                platform,
            },
        );
    }

    fn remember_wire_worktree_key(
        &mut self,
        workspace_id: &str,
        remote_workspace_id: &str,
        repo_root: &str,
        platform: crate::ssh::runtime::RemotePlatform,
        worktree_key: Option<&str>,
    ) {
        let Some(desktop_key) = worktree_key else {
            return;
        };
        let wire_key = if let Some(slug) = desktop_key.strip_prefix("wt:") {
            let Some(folder) = folder_of(workspace_id, Some(desktop_key)) else {
                return;
            };
            if repo_root.is_empty() || slug.is_empty() {
                return;
            }
            let path =
                crate::ssh::worktree::remote_worktree_path(platform, repo_root, &folder, slug);
            ferryx_foundation::worktree_naming::worktree_layout_key(&path, remote_workspace_id)
        } else if desktop_key.starts_with("ext:") {
            desktop_key.to_owned()
        } else {
            return;
        };
        let entries = self
            .wire_worktree_keys
            .entry(workspace_id.to_owned())
            .or_default();
        entries.retain(|(wire, _)| wire != &wire_key);
        entries.push((wire_key, desktop_key.to_owned()));
        if entries.len() > MAX_LAYOUT_BUCKETS {
            entries.remove(0);
        }
    }

    pub(super) fn forget_worktree(&mut self, workspace_id: &str, desktop_key: &str) {
        if let Some(entries) = self.wire_worktree_keys.get_mut(workspace_id) {
            entries.retain(|(_, desktop)| desktop != desktop_key);
            if entries.is_empty() {
                self.wire_worktree_keys.remove(workspace_id);
            }
        }
    }

    fn is_active_workspace_entry(
        &self,
        entry_host: &str,
        entry_generation: u64,
        ssh_workspace_id: &str,
    ) -> bool {
        self.workspace_links
            .get(ssh_workspace_id)
            .is_some_and(|link| link.host_id == entry_host && link.generation == entry_generation)
    }

    fn desktop_worktree_key(
        &self,
        ssh_workspace_id: &str,
        remote_workspace_id: &str,
        target_key: Option<&str>,
    ) -> Option<String> {
        let key = target_key?;
        if key == "main" {
            return Some("main".to_owned());
        }
        let entries = self.wire_worktree_keys.get(ssh_workspace_id)?;
        if let Some((_, desktop)) = entries.iter().find(|(wire, _)| wire == key) {
            return Some(desktop.clone());
        }
        let slug = key.strip_prefix("wt:").filter(|slug| !slug.is_empty())?;
        let link = self.workspace_links.get(ssh_workspace_id)?;
        if link.repo_root.is_empty() {
            return None;
        }
        let path = crate::ssh::worktree::remote_worktree_path(
            link.platform,
            &link.repo_root,
            remote_workspace_id,
            slug,
        );
        let computed =
            ferryx_foundation::worktree_naming::worktree_layout_key(&path, ssh_workspace_id);
        entries
            .iter()
            .any(|(_, desktop)| desktop == &computed)
            .then_some(computed)
    }

    pub(super) fn forget_workspace(&mut self, workspace_id: &str) {
        self.workspaces
            .retain(|(_, _, ssh_workspace_id), _| ssh_workspace_id != workspace_id);
        self.workspace_links.remove(workspace_id);
        self.wire_worktree_keys.remove(workspace_id);
        self.pending
            .retain(|_, pane| pane.workspace_id != workspace_id);
        self.checks.retain(|key, _| key.0 != workspace_id);
        self.probing.unlinked.remove(workspace_id);
        self.compared.retain(|(_, _, _, key)| key.0 != workspace_id);
    }

    /// Translates a paired host's layout change announcement into `workspace_layout_changed`
    /// events for any `ssh:` workspace forwarded to `host_id`.
    pub(super) fn layout_change_events(
        &self,
        host_id: &str,
        change: Option<&crate::paired_host::fleet_watcher::PairedLayoutChange>,
    ) -> Vec<crate::daemon::protocol::DaemonRemoteEvent> {
        match change {
            Some(change) => {
                let mut workspaces = HashSet::new();
                for ((entry_host, entry_gen, ssh_workspace_id), remote_workspace_id) in
                    &self.workspaces
                {
                    if entry_host == host_id
                        && remote_workspace_id == &change.workspace_id
                        && self.is_active_workspace_entry(entry_host, *entry_gen, ssh_workspace_id)
                    {
                        workspaces.insert(ssh_workspace_id.as_str());
                    }
                }
                let mut workspaces: Vec<&str> = workspaces.into_iter().collect();
                workspaces.sort_unstable();
                workspaces
                    .into_iter()
                    .map(|workspace_id| {
                        let worktree_key = self.desktop_worktree_key(
                            workspace_id,
                            &change.workspace_id,
                            change.worktree_key.as_deref(),
                        );
                        super::pane_continuity::announce::workspace_layout_changed_event(
                            workspace_id,
                            worktree_key.as_deref(),
                            change.revision,
                        )
                    })
                    .collect()
            }
            None => {
                let mut workspaces: Vec<&str> = self
                    .workspace_links
                    .iter()
                    .filter(|(_, link)| link.host_id == host_id)
                    .map(|(ssh_workspace_id, _)| ssh_workspace_id.as_str())
                    .collect();
                workspaces.sort_unstable();
                workspaces
                    .into_iter()
                    .map(|workspace_id| {
                        super::pane_continuity::announce::workspace_layout_changed_event(
                            workspace_id,
                            None,
                            0,
                        )
                    })
                    .collect()
            }
        }
    }
}

/// The daemon that owns the documents of one `ssh:` workspace.
struct Target {
    service: PairedHostService,
    view: HostView,
    repo_root: String,
    platform: crate::ssh::runtime::RemotePlatform,
}

enum Forwarded<T> {
    /// The target cannot hold this document, or not yet; this daemon keeps it.
    Local,
    /// No link to the target yet, so what it holds is unknown.
    Unlinked,
    Unreachable,
    Answer(T),
}

/// The folder an SSH project keeps its managed worktrees in. The target knows the project by an id of
/// its own, whose folder can hold the same slug.
fn folder_of(workspace_id: &str, worktree_key: Option<&str>) -> Option<String> {
    worktree_key?.strip_prefix("wt:")?;
    crate::ssh::worktree::remote_ws_segment(workspace_id).ok()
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

fn compared_key(
    target: &Target,
    remote_workspace: &str,
    workspace_id: &str,
    worktree_key: Option<&str>,
) -> (String, u64, String, DocumentKey) {
    (
        target.view.host_id.clone(),
        target.view.generation.0,
        remote_workspace.to_owned(),
        document_key(workspace_id, worktree_key),
    )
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

/// The target's platform decides what is absolute, not this one's.
fn is_target_absolute(cwd: &str) -> bool {
    cwd.starts_with(['/', '\\']) || cwd.as_bytes().get(1) == Some(&b':')
}

/// `cwd` of a session outside any managed worktree, which can be relative to the repository.
pub(super) fn target_path(repo_root: &str, cwd: &str) -> PathBuf {
    if is_target_absolute(cwd) {
        return PathBuf::from(cwd);
    }
    let relative = cwd.strip_prefix("./").unwrap_or(cwd);
    if relative == "." {
        return PathBuf::from(repo_root);
    }
    PathBuf::from(format!(
        "{}/{relative}",
        repo_root.trim_end_matches(['/', '\\'])
    ))
}

impl DaemonSessionService {
    /// Finds where the panes without a folder run: in the session list of the daemon behind them,
    /// else in the layout they were saved in. After a restart of this daemon, and for a pane
    /// adopted from another desktop, nothing here recorded it. A pane that its target's complete
    /// list no longer has is over and left out, and so is one that nothing places while its close
    /// is on the way; any other that stays unknown keeps no folder.
    pub(super) async fn locate_ssh_panes(
        &self,
        workspace_id: &str,
        panes: &mut Vec<WorkspacePane>,
    ) {
        let (store, workspace) = (self.ssh_store_path.clone(), workspace_id.to_owned());
        let repo_root = ferryx_foundation::blocking::run_blocking(move || {
            crate::ssh::projects::resolve(&store, &workspace)
        })
        .await
        .ok()
        .map(|(project, _)| project.repo_root);
        let service = self.paired_hosts.lock().clone();
        let mut lists: HashMap<(String, u64), Option<Arc<m::Sessions>>> = HashMap::new();
        let mut over = HashSet::new();
        for pane in panes.iter_mut() {
            if pane.cwd.is_some() {
                continue;
            }
            let (Some(service), Some(descriptor)) = (
                service.as_ref(),
                self.terminal_service.paired().descriptor(&pane.id),
            ) else {
                continue;
            };
            let host = (descriptor.host_id, descriptor.generation.0);
            let known = lists.get(&host).cloned();
            let listed = match known {
                Some(listed) => listed,
                None => {
                    let listed = crate::ssh::daemon_route::list_target_sessions(
                        service,
                        &host.0,
                        descriptor.generation,
                    )
                    .await;
                    lists.insert(host, listed.clone());
                    listed
                }
            };
            let Some(listed) = listed else {
                continue;
            };
            let own = &descriptor.target.session_id;
            let row = listed
                .sessions
                .iter()
                .find(|row| row.target.session_id == *own)
                .or_else(|| {
                    listed.sessions.iter().find(|row| {
                        row.continuity.as_ref().is_some_and(|continuity| {
                            continuity.recovered_from.as_ref() == Some(own)
                        })
                    })
                });
            let Some(row) = row else {
                if listed.completeness == m::Completeness::Complete
                    && listed.unavailable_workspace_ids.is_empty()
                {
                    over.insert(pane.id.clone());
                }
                continue;
            };
            pane.owner_session_id = Some(row.target.session_id.clone());
            pane.worktree.clone_from(&row.worktree);
            pane.cwd = if row.worktree.is_some() {
                is_target_absolute(&row.cwd).then(|| PathBuf::from(&row.cwd))
            } else {
                repo_root
                    .as_deref()
                    .filter(|_| !row.cwd.is_empty())
                    .map(|root| target_path(root, &row.cwd))
            };
        }
        panes.retain(|pane| !over.contains(&pane.id));

        let saved = self.pane_continuity.layouts();
        for layout in saved
            .layouts
            .iter()
            .filter(|layout| layout.workspace_id == workspace_id)
        {
            let (cwd, key) = match layout.worktree_key.as_deref() {
                Some("main") => (repo_root.as_deref().map(PathBuf::from), None),
                key => (None, key.map(str::to_owned)),
            };
            let shown = backend_ids(&mut layout.tabs.clone());
            for pane in panes.iter_mut().filter(|pane| {
                pane.cwd.is_none()
                    && pane.worktree.is_none()
                    && pane.layout_key.is_none()
                    && shown.contains(&pane.id)
            }) {
                pane.cwd.clone_from(&cwd);
                pane.layout_key.clone_from(&key);
            }
        }
        let closing = self.close_intents().await;
        panes.retain(|pane| {
            pane.cwd.is_some()
                || pane.worktree.is_some()
                || pane.layout_key.is_some()
                || !closing.iter().any(|intent| intent.names(&pane.id))
        });
    }

    /// The layout kept here for a target that cannot hold it.
    async fn local_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> m::SharedLayout {
        let layout = self.layout_for(workspace_id, worktree_key);
        if layout.revision > 0 && crate::ssh::projects::is_remote(workspace_id) {
            if let Err(error) = self
                .keep_plain(plain_layout_key(workspace_id, worktree_key))
                .await
            {
                tracing::warn!(error = %error.message, "Could not note a layout kept for an SSH target");
            }
        }
        layout
    }

    /// Call before a layout is written here: a target that gets Ferryx later takes it over. `false`
    /// when that could not be noted.
    pub(super) async fn note_local_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> bool {
        !crate::ssh::projects::is_remote(workspace_id)
            || self
                .keep_plain(plain_layout_key(workspace_id, worktree_key))
                .await
                .is_ok()
    }

    async fn put_local_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        base: m::LayoutBase,
        tabs: Vec<m::SharedTab>,
    ) -> Result<m::SharedLayout, LayoutPutError> {
        if !self.note_local_layout(workspace_id, worktree_key).await {
            return Err(LayoutPutError::Unavailable);
        }
        self.put_layout_for(workspace_id, worktree_key, base, tabs)
            .await
    }

    async fn put_local_view(
        &self,
        workspace_id: &str,
        base_revision: u64,
        worktree_order: Option<Vec<String>>,
        read: Vec<m::PaneMarkRead>,
    ) -> Result<m::WorkspaceView, ViewPutError> {
        if crate::ssh::projects::is_remote(workspace_id)
            && self.keep_plain(plain_view_key(workspace_id)).await.is_err()
        {
            return Err(ViewPutError::Unavailable);
        }
        self.workspace_views
            .put(workspace_id, base_revision, worktree_order, read)
            .await
    }

    /// The daemon that owns the documents of `workspace_id`. An SSH workspace is never kept here for
    /// want of a link or a lookup: that would open a second writable copy. It is once its machine
    /// answered that it has no Ferryx.
    async fn ssh_target(&self, workspace_id: &str) -> Forwarded<Target> {
        if !crate::ssh::projects::is_remote(workspace_id) {
            return Forwarded::Local;
        }
        let Some(service) = self.paired_hosts.lock().clone() else {
            return Forwarded::Local;
        };
        let hosts = match service.list().await {
            Ok(hosts) => hosts,
            Err(error) => {
                tracing::debug!(code = %error.code, "Could not list the paired hosts");
                return Forwarded::Unreachable;
            }
        };
        let unlinked = hosts.iter().all(|host| host.ssh_host_id.is_none());
        let (store, workspace) = (self.ssh_store_path.clone(), workspace_id.to_owned());
        let path = self.plain_targets_path();
        let looked_up = ferryx_foundation::blocking::run_blocking(move || {
            let (project, host) = crate::ssh::projects::resolve(&store, &workspace)?;
            let answer = super::plain_ssh_targets::load(&path)
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "Could not read the SSH targets without Ferryx");
                    Default::default()
                })
                .remove(&plain_host_key(&project.host_id));
            let connection = plain_connection(&host);
            let is_current = answer.as_deref() == Some(connection.as_str());
            let host = UnlinkedHost {
                connection: format!("{connection} {:?}", host.auth_method),
                id: host.id,
            };
            Ok((project, host, answer.is_some(), is_current))
        })
        .await;
        let (project, ssh_host, was_plain, is_plain) = match looked_up {
            Ok(found) => found,
            Err(error) => {
                self.ssh_documents
                    .lock()
                    .probing
                    .unlinked
                    .remove(workspace_id);
                tracing::debug!(error = %error.message, "Could not look up an SSH project");
                return if unlinked {
                    Forwarded::Unlinked
                } else {
                    Forwarded::Unreachable
                };
            }
        };
        let aliases = match service.ssh_aliases().await {
            Ok(aliases) => aliases,
            Err(error) => {
                tracing::debug!(code = %error.code, "Could not read the linked SSH hosts");
                return Forwarded::Unreachable;
            }
        };
        let linked = hosts
            .into_iter()
            .find(|host| reaches_by_ssh(host, &aliases, &project.host_id));
        let platform = project
            .platform
            .unwrap_or(crate::ssh::runtime::RemotePlatform::Posix);
        {
            let mut documents = self.ssh_documents.lock();
            if let Some(view) = &linked {
                documents.probing.unlinked.remove(workspace_id);
                documents.link_workspace(
                    workspace_id,
                    &view.host_id,
                    view.generation.0,
                    &project.repo_root,
                    platform,
                );
            } else {
                documents
                    .probing
                    .unlinked
                    .insert(workspace_id.to_owned(), ssh_host);
            }
        }
        match linked {
            Some(view) => {
                // It must not count again should the link go away.
                if was_plain {
                    self.drop_plain(plain_host_key(&project.host_id)).await;
                }
                Forwarded::Answer(Target {
                    service,
                    view,
                    repo_root: project.repo_root,
                    platform,
                })
            }
            None if is_plain => Forwarded::Local,
            None => Forwarded::Unlinked,
        }
    }

    /// Whether this daemon keeps the layouts of `workspace_id`: `None` while that is unknown.
    pub(super) async fn keeps_layouts_of(&self, workspace_id: &str) -> Option<bool> {
        match self.ssh_target(workspace_id).await {
            Forwarded::Local => Some(true),
            Forwarded::Answer(_) => Some(false),
            Forwarded::Unlinked | Forwarded::Unreachable => None,
        }
    }

    /// Whether the target dropped `remote`, which it answers with an empty document. The cached
    /// id is then forgotten, so the next request registers the project again.
    async fn target_dropped_project(
        &self,
        target: &Target,
        workspace_id: &str,
        remote: &str,
        layout: &m::SharedLayout,
    ) -> bool {
        if layout.revision != 0 {
            return false;
        }
        let Ok(OperationResult::Projects(listed)) = target.execute(Operation::Projects).await
        else {
            return false;
        };
        // The listing names unavailable projects by the id this desktop would show.
        let shown = crate::paired_host::projects::id(&target.view.host_id, remote);
        if listed.completeness != m::Completeness::Complete
            || listed
                .projects
                .iter()
                .any(|row| row.remote_workspace_id == remote)
            || listed.unavailable_workspace_ids.contains(&shown)
        {
            return false;
        }
        self.ssh_documents.lock().workspaces.remove(&(
            target.view.host_id.clone(),
            target.view.generation.0,
            workspace_id.to_owned(),
        ));
        true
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
        // A fresh request: a replayed one would answer the id of a registration since removed.
        let request = format!("{workspace_id}:{}", uuid::Uuid::new_v4());
        let registered = crate::ssh::daemon_route::register_project(
            &target.service,
            &target.view,
            &request,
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
            if let Some((host, session)) = pending_parts(&id) {
                let name = (host == target.view.host_id).then(|| session.to_owned());
                names.insert(id.clone(), name.unwrap_or_default());
                continue;
            }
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
            } else {
                // Anything else names nothing the target runs.
                names.insert(id, String::new());
            }
        }
        rename_backend_ids(tabs, &names);
    }

    /// Rewrites the target's session ids into this daemon's proxy ids, opening a proxy for a
    /// session another client created, and moving a pane whose session the target restored. A
    /// session with no pane yet (not running, or not listed) reads as a pending leaf.
    async fn to_proxy_ids(
        &self,
        target: &Target,
        remote_workspace: &str,
        workspace_id: &str,
        worktree_key: Option<&str>,
        tabs: &mut [m::SharedTab],
    ) {
        let key = document_key(workspace_id, worktree_key);
        let shown = backend_ids(tabs);
        if shown.is_empty() {
            self.ssh_documents.lock().prune(&key, &shown);
            return;
        }
        let mut names = self.target_proxies(target).await;
        let mut pending = HashMap::new();
        let mut listing_failed = false;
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
                    listing_failed = true;
                    Vec::new()
                }
            };
            for row in rows {
                let session = &row.target.session_id;
                if !shown.contains(session) || names.contains_key(session) {
                    continue;
                }
                if !row.running {
                    pending.insert(
                        session.clone(),
                        PendingPane {
                            workspace_id: workspace_id.to_owned(),
                            cwd: row.cwd.clone(),
                            cols: row.cols,
                            rows: row.rows,
                            continuity: row.continuity.clone(),
                            target: Some(row.target.clone()),
                            documents: HashSet::new(),
                        },
                    );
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
        {
            let mut documents = self.ssh_documents.lock();
            for session in shown {
                let id = pending_id(&target.view.host_id, &session);
                if names.contains_key(&session) {
                    documents.pending.remove(&id);
                    continue;
                }
                let previous = documents.pending.remove(&id);
                let mut shown_in = previous
                    .as_ref()
                    .map(|pane| pane.documents.clone())
                    .unwrap_or_default();
                shown_in.insert(key.1.clone());
                // A failed list says nothing new about a leaf already known.
                let mut pane = pending
                    .remove(&session)
                    .or(previous.filter(|_| listing_failed))
                    .unwrap_or_else(|| PendingPane {
                        workspace_id: workspace_id.to_owned(),
                        cwd: String::new(),
                        cols: 80,
                        rows: 24,
                        continuity: None,
                        target: None,
                        documents: HashSet::new(),
                    });
                pane.documents = shown_in;
                documents.pending.insert(id.clone(), pane);
                names.insert(session, id);
            }
        }
        rename_backend_ids(tabs, &names);
        let shown = backend_ids(tabs);
        self.ssh_documents.lock().prune(&key, &shown);
    }

    /// Closes what the pending leaf `id` stands for through the saved close intents, so that a
    /// slow target keeps neither the user waiting nor the close lost; `None` for any other id.
    pub(crate) async fn close_pending_pane(&self, id: &str) -> Option<Result<(), String>> {
        let (host, session) = pending_parts(id)?;
        Some(self.save_pending_close(id, host, session).await)
    }

    async fn save_pending_close(&self, id: &str, host: &str, session: &str) -> Result<(), String> {
        let (workspace, target) = self
            .ssh_documents
            .lock()
            .pending
            .get(id)
            .map(|pane| (pane.workspace_id.clone(), pane.target.clone()))
            .ok_or("SESSION_NOT_FOUND")?;
        let service = self.paired_hosts.lock().clone().ok_or("HOST_UNAVAILABLE")?;
        let generation = service
            .list()
            .await
            .map_err(|_| "HOST_UNAVAILABLE")?
            .into_iter()
            .find(|row| row.host_id == host)
            .map(|row| row.generation)
            .ok_or("HOST_UNAVAILABLE")?;
        self.defer_close(super::paired_close::CloseIntent {
            host_id: host.to_owned(),
            generation,
            session_id: session.to_owned(),
            target,
            workspace_id: Some(workspace),
            request_id: uuid::Uuid::new_v4().to_string(),
            local_ids: vec![id.to_owned()],
        })
        .await?;
        self.ssh_documents.lock().pending.remove(id);
        Ok(())
    }

    /// Asks the target to restore the session of a pending leaf again.
    pub(crate) async fn retry_pending_pane(
        &self,
        id: &str,
    ) -> Option<Result<(), MachineSpawnFailure>> {
        let (host, session) = pending_parts(id)?;
        let workspace = self
            .ssh_documents
            .lock()
            .pending
            .get(id)
            .map(|pane| pane.workspace_id.clone());
        let target = match workspace {
            Some(workspace) => self.ssh_target(&workspace).await,
            None => Forwarded::Local,
        };
        let Forwarded::Answer(target) = target else {
            return Some(Err("HOST_UNAVAILABLE".into()));
        };
        if target.view.host_id != host {
            return Some(Err("SESSION_NOT_FOUND".into()));
        }
        let restored = target
            .execute(Operation::RestorePane {
                session_id: session.to_owned(),
            })
            .await;
        if restored.is_ok() {
            if let Some(pane) = self.ssh_documents.lock().pending.get_mut(id) {
                pane.continuity = None;
            }
            // Wakes parked reads so they watch the restore.
            self.layout_generation
                .send_modify(|generation| *generation = generation.wrapping_add(1));
            // Clients that do not wait on the document read it again.
            self.pane_continuity.announce_layouts_read_again();
        }
        Some(restored.map(|_| ()).map_err(|error| {
            // The host names what still runs the pane's agent.
            let survivor = error.machine_error.as_ref().and_then(|refused| {
                let pid = refused.details.get("survivorPid")?.as_u64()?;
                let command = refused.details.get("survivorCommand")?.as_str()?;
                Some((u32::try_from(pid).ok()?, command.to_owned()))
            });
            MachineSpawnFailure {
                survivor,
                ..error.code.into()
            }
        }))
    }

    fn holds_unsettled(&self, layout: &m::SharedLayout) -> bool {
        let shown = backend_ids(&mut layout.tabs.clone());
        let documents = self.ssh_documents.lock();
        shown.iter().any(|id| {
            documents
                .pending
                .get(id)
                .is_some_and(PendingPane::unsettled)
        })
    }

    fn recheck_interval(&self) -> Duration {
        self.ssh_documents.lock().recheck.unwrap_or(PENDING_RECHECK)
    }

    #[cfg(feature = "test-support")]
    pub fn set_ssh_pending_recheck_for_test(&self, interval: Duration) {
        self.ssh_documents.lock().recheck = Some(interval);
    }

    /// Reads the document from the target once for all clients waiting on it.
    async fn check_document(&self, workspace_id: &str, worktree_key: Option<&str>) {
        let check = Arc::clone(
            self.ssh_documents
                .lock()
                .checks
                .entry(document_key(workspace_id, worktree_key))
                .or_default(),
        );
        let mut last = check.lock().await;
        if last.is_some_and(|at| at.elapsed() < self.recheck_interval()) {
            return;
        }
        Box::pin(self.read_layout(workspace_id, worktree_key)).await;
        *last = Some(Instant::now());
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
        self.record_ssh_pane_project(&id, workspace_id).await?;
        self.record_desktop_geometry(&id, session.cols, session.rows);
        Ok(id)
    }

    /// Records a pane that was attached to a running target session as one of the `ssh:` project
    /// `workspace_id`, so that a restarted daemon still knows both.
    pub(super) async fn record_target_pane(
        &self,
        id: &str,
        workspace_id: &str,
    ) -> Result<(), IpcError> {
        self.terminal_service
            .paired()
            .persist_descriptors()
            .await
            .map_err(IpcError::internal)?;
        self.record_ssh_pane_project(id, workspace_id).await
    }

    /// A pane of one project stays there when an overlapping one attaches to it as well.
    async fn record_ssh_pane_project(&self, id: &str, workspace_id: &str) -> Result<(), IpcError> {
        let (panes, pane, workspace) = (
            self.paired_ssh_panes_path(),
            id.to_owned(),
            workspace_id.to_owned(),
        );
        let adopted = self.adopted_ssh_panes_path();
        let project = ferryx_foundation::blocking::run_blocking(move || {
            let record = || -> Result<String, String> {
                // A pane with a record but no mark is one this desktop created. The mark goes
                // first: a crash in between must not leave the pane looking like its own.
                if !super::paired_ssh_panes::load(&panes)?.contains_key(&pane) {
                    super::paired_ssh_panes::insert(&adopted, &pane, &workspace)?;
                }
                super::paired_ssh_panes::link(&panes, &pane, &workspace)
            };
            record().map_err(IpcError::internal)
        })
        .await?;
        self.session_router
            .register_workspace(id, &project, Some(self.ssh_store_path.clone()));
        Ok(())
    }

    /// Turns a document the target answered with into the local one and keeps it for when the
    /// target is unreachable. A target that never had one is first seeded from the local
    /// document; its compare-and-set on revision 0 makes that happen once.
    ///
    /// On first contact the copy kept here may be another document with the target's revision. Its
    /// readers would then hear of no change and their edits would be taken for edits of the target's,
    /// so the target's document is saved again unchanged, which raises its revision.
    ///
    /// Tabs of a layout kept here while the target had no Ferryx are added to the target's document:
    /// their readers would take its lack of them for a close. Where the two do not fit into one
    /// document the answer is `None` and the layout stays here with all its panes, still editable,
    /// until enough tabs were closed on either side; every read tries again.
    async fn adopt_layout(
        &self,
        target: &Target,
        workspace_id: &str,
        remote_workspace: &str,
        mut layout: m::SharedLayout,
    ) -> Option<m::SharedLayout> {
        let worktree_key = layout.worktree_key.clone();
        let compared = compared_key(
            target,
            remote_workspace,
            workspace_id,
            worktree_key.as_deref(),
        );
        let first_contact = !self.ssh_documents.lock().compared.contains(&compared);
        let local = self.layout_for(workspace_id, worktree_key.as_deref());
        let mut seeded_here = false;
        let plain_key = plain_layout_key(workspace_id, worktree_key.as_deref());
        let Ok(kept_plain) = self.plain_recorded(plain_key.clone()).await else {
            return Some(local);
        };
        if layout.revision == 0 && local.revision > 0 && !local.tabs.is_empty() {
            let mut tabs = local.tabs.clone();
            self.to_target_ids(target, &mut tabs).await;
            if kept_plain && !super::session_service::validate_layout_tabs(&tabs) {
                return None;
            }
            let seeded = target
                .execute(Operation::LayoutPut {
                    workspace_id: remote_workspace.to_owned(),
                    worktree_key: layout.worktree_key.clone(),
                    worktree_folder: folder_of(workspace_id, worktree_key.as_deref()),
                    base_revision: 0,
                    base_start_id: None,
                    tabs,
                })
                .await;
            match seeded {
                Ok(OperationResult::Layout(stored)) => {
                    layout = stored;
                    seeded_here = true;
                }
                Ok(OperationResult::LayoutConflict(stored)) => layout = stored,
                // The local document stays until the target takes it.
                _ => return Some(local),
            }
        }
        if kept_plain && !seeded_here {
            let mut missing: Vec<_> = local
                .tabs
                .iter()
                .filter(|tab| layout.tabs.iter().all(|theirs| theirs.id != tab.id))
                .cloned()
                .collect();
            if !missing.is_empty() {
                self.to_target_ids(target, &mut missing).await;
                let mut tabs = layout.tabs.clone();
                tabs.append(&mut missing);
                if !super::session_service::validate_layout_tabs(&tabs) {
                    tracing::warn!(
                        workspace_id,
                        "The tabs kept for an SSH target do not fit its layout yet"
                    );
                    return None;
                }
                let added = target
                    .execute(Operation::LayoutPut {
                        workspace_id: remote_workspace.to_owned(),
                        worktree_key: worktree_key.clone(),
                        worktree_folder: folder_of(workspace_id, worktree_key.as_deref()),
                        base_revision: layout.revision,
                        base_start_id: layout.start_id.clone(),
                        tabs,
                    })
                    .await;
                match added {
                    Ok(OperationResult::Layout(stored)) => layout = stored,
                    // The next answer is merged instead.
                    _ => return Some(local),
                }
            }
        }
        if first_contact && !seeded_here && layout.revision > 0 && layout.revision == local.revision
        {
            let mut kept = local.tabs.clone();
            self.to_target_ids(target, &mut kept).await;
            if kept != layout.tabs {
                let raised = target
                    .execute(Operation::LayoutPut {
                        workspace_id: remote_workspace.to_owned(),
                        worktree_key: worktree_key.clone(),
                        worktree_folder: folder_of(workspace_id, worktree_key.as_deref()),
                        base_revision: layout.revision,
                        base_start_id: layout.start_id.clone(),
                        tabs: layout.tabs.clone(),
                    })
                    .await;
                match raised {
                    Ok(
                        OperationResult::Layout(stored) | OperationResult::LayoutConflict(stored),
                    ) => layout = stored,
                    // Not compared yet: no write is sent until the next answer settles it.
                    _ => return Some(local),
                }
            }
        }
        layout.workspace_id = workspace_id.to_owned();
        layout.worktree_key.clone_from(&worktree_key);
        self.to_proxy_ids(
            target,
            remote_workspace,
            workspace_id,
            worktree_key.as_deref(),
            &mut layout.tabs,
        )
        .await;
        self.cache_layout(layout.clone()).await;
        self.ssh_documents.lock().compared.insert(compared);
        if kept_plain {
            self.drop_plain(plain_key).await;
        }
        Some(layout)
    }

    fn is_compared(
        &self,
        target: &Target,
        remote_workspace: &str,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> bool {
        let key = compared_key(target, remote_workspace, workspace_id, worktree_key);
        self.ssh_documents.lock().compared.contains(&key)
    }

    fn remember_ssh_worktree_key(
        &self,
        target: &Target,
        workspace_id: &str,
        remote_workspace_id: &str,
        worktree_key: Option<&str>,
    ) {
        self.ssh_documents.lock().remember_wire_worktree_key(
            workspace_id,
            remote_workspace_id,
            &target.repo_root,
            target.platform,
            worktree_key,
        );
    }

    async fn forward_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> Forwarded<m::SharedLayout> {
        let target = match self.ssh_target(workspace_id).await {
            Forwarded::Answer(target) => target,
            Forwarded::Local => return Forwarded::Local,
            Forwarded::Unlinked => return Forwarded::Unlinked,
            Forwarded::Unreachable => return Forwarded::Unreachable,
        };
        let remote = match self.target_workspace(&target, workspace_id).await {
            Forwarded::Answer(remote) => remote,
            Forwarded::Local => return Forwarded::Local,
            Forwarded::Unlinked => return Forwarded::Unlinked,
            Forwarded::Unreachable => return Forwarded::Unreachable,
        };
        self.remember_ssh_worktree_key(&target, workspace_id, &remote, worktree_key);
        match target
            .execute(Operation::LayoutGet {
                workspace_id: remote.clone(),
                worktree_key: worktree_key.map(str::to_owned),
                worktree_folder: folder_of(workspace_id, worktree_key),
                after_revision: None,
            })
            .await
        {
            Ok(OperationResult::Layout(mut layout)) => {
                // A target without worktree buckets echoes no key.
                layout.worktree_key = worktree_key.map(str::to_owned);
                if self
                    .target_dropped_project(&target, workspace_id, &remote, &layout)
                    .await
                {
                    return Forwarded::Unreachable;
                }
                self.adopt_layout(&target, workspace_id, &remote, layout)
                    .await
                    .map_or(Forwarded::Local, Forwarded::Answer)
            }
            Ok(_) => Forwarded::Unreachable,
            Err(error) => target.failed(error),
        }
    }

    /// The layout document a client reads now: the owner's, or the last one kept here while the
    /// owner does not answer. `None` for an SSH workspace whose machine is not linked yet.
    pub async fn read_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> Option<m::SharedLayout> {
        let asked = worktree_key.map(str::to_owned);
        let (_, document) = self.document_of(workspace_id, worktree_key).await;
        let worktree_key = document.as_deref();
        let mut layout = match self.forward_layout(workspace_id, worktree_key).await {
            Forwarded::Answer(layout) => layout,
            Forwarded::Local => {
                self.probe_later(workspace_id);
                self.local_layout(workspace_id, worktree_key).await
            }
            Forwarded::Unreachable => self.layout_for(workspace_id, worktree_key),
            Forwarded::Unlinked => {
                self.probe_later(workspace_id);
                return None;
            }
        };
        layout.worktree_key = asked;
        self.hide_closing(&mut layout.tabs).await;
        Some(layout)
    }

    /// The document its owner holds now, after linking a machine that is not linked yet; `None`
    /// when that is an SSH target that does not answer.
    pub async fn read_current_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> Option<m::SharedLayout> {
        let asked = worktree_key.map(str::to_owned);
        let (_, document) = self.document_of(workspace_id, worktree_key).await;
        let worktree_key = document.as_deref();
        let mut read = self.forward_layout(workspace_id, worktree_key).await;
        let ask = match read {
            Forwarded::Unlinked => true,
            Forwarded::Local => self.plain_answer_is_old(workspace_id),
            Forwarded::Unreachable | Forwarded::Answer(_) => false,
        };
        if ask {
            match self.link_ssh_machine(workspace_id).await {
                Ok(LinkAnswer::Linked | LinkAnswer::Plain) => {
                    read = self.forward_layout(workspace_id, worktree_key).await;
                }
                Ok(LinkAnswer::Unclear) if matches!(read, Forwarded::Unlinked) => {
                    return Some(m::SharedLayout::empty_for(workspace_id, worktree_key));
                }
                Ok(LinkAnswer::Unclear) => {}
                Err(error) => {
                    tracing::debug!(error = %error.message, "Could not link an SSH machine to read its layout");
                }
            }
        }
        let mut layout = match read {
            Forwarded::Answer(layout) => layout,
            Forwarded::Local => self.local_layout(workspace_id, worktree_key).await,
            Forwarded::Unlinked | Forwarded::Unreachable => return None,
        };
        layout.worktree_key = asked;
        self.hide_closing(&mut layout.tabs).await;
        Some(layout)
    }

    /// The long-poll of [`Self::read_layout`]. With the target unreachable it parks on the last
    /// known document, so a client does not spin. It also answers when this daemon renames a
    /// leaf under the client's revision, including one of `pending_leaves` renamed before the
    /// client polled. `None` at once while the machine is not linked.
    pub async fn await_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        after_revision: u64,
        pending_leaves: &[String],
        timeout: Duration,
    ) -> Option<m::SharedLayout> {
        let (_, document) = self.document_of(workspace_id, worktree_key).await;
        let mut layout = self
            .await_stored_layout(
                workspace_id,
                document.as_deref(),
                after_revision,
                pending_leaves,
                timeout,
            )
            .await?;
        layout.worktree_key = worktree_key.map(str::to_owned);
        self.hide_closing(&mut layout.tabs).await;
        Some(layout)
    }

    async fn await_stored_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        after_revision: u64,
        pending_leaves: &[String],
        timeout: Duration,
    ) -> Option<m::SharedLayout> {
        match self.ssh_target(workspace_id).await {
            Forwarded::Unlinked => {
                self.probe_later(workspace_id);
                return None;
            }
            Forwarded::Local => self.probe_later(workspace_id),
            Forwarded::Unreachable | Forwarded::Answer(_) => {}
        }
        let deadline = Instant::now() + timeout;
        let mut changes = self.layout_generation.subscribe();
        let held = self.layout_for(workspace_id, worktree_key);
        if held.revision == after_revision && !pending_leaves.is_empty() {
            let shown = backend_ids(&mut held.tabs.clone());
            if pending_leaves.iter().any(|id| !shown.contains(id)) {
                return Some(held);
            }
        }
        loop {
            let current = self.layout_for(workspace_id, worktree_key);
            let now = Instant::now();
            if current != held || now >= deadline {
                return Some(current);
            }
            if current.revision == after_revision && self.holds_unsettled(&current) {
                tokio::select! {
                    _ = changes.changed() => {}
                    _ = tokio::time::sleep(self.recheck_interval().min(deadline - now)) => {
                        self.check_document(workspace_id, worktree_key).await;
                    }
                }
                continue;
            }
            let target = match self.ssh_target(workspace_id).await {
                Forwarded::Answer(target) => target,
                Forwarded::Unlinked => return None,
                Forwarded::Local | Forwarded::Unreachable => {
                    return Some(
                        self.wait_layout_for(
                            workspace_id,
                            worktree_key,
                            after_revision,
                            deadline - now,
                        )
                        .await,
                    );
                }
            };
            let remote = match self.target_workspace(&target, workspace_id).await {
                Forwarded::Answer(remote) => remote,
                Forwarded::Local | Forwarded::Unlinked | Forwarded::Unreachable => {
                    return Some(
                        self.wait_layout_for(
                            workspace_id,
                            worktree_key,
                            after_revision,
                            deadline - now,
                        )
                        .await,
                    );
                }
            };
            // The client's revision may still be the one of another document kept here.
            if !self.is_compared(&target, &remote, workspace_id, worktree_key) {
                Box::pin(self.forward_layout(workspace_id, worktree_key)).await;
                if self.is_compared(&target, &remote, workspace_id, worktree_key) {
                    continue;
                }
                return Some(
                    self.wait_layout_for(
                        workspace_id,
                        worktree_key,
                        after_revision,
                        deadline - now,
                    )
                    .await,
                );
            }
            // Only the read is raced: adopting an answer opens panes and must not be cancelled.
            self.remember_ssh_worktree_key(&target, workspace_id, &remote, worktree_key);
            let fetch = target.execute(Operation::LayoutGet {
                workspace_id: remote.clone(),
                worktree_key: worktree_key.map(str::to_owned),
                worktree_folder: folder_of(workspace_id, worktree_key),
                after_revision: Some(after_revision),
            });
            tokio::pin!(fetch);
            let answer = loop {
                tokio::select! {
                    answer = &mut fetch => break Some(answer),
                    _ = changes.changed() => {
                        let cached = self.layout_for(workspace_id, worktree_key);
                        if cached != held || self.holds_unsettled(&cached) {
                            break None;
                        }
                    }
                }
            };
            match answer {
                None => continue,
                Some(Ok(OperationResult::Layout(mut layout))) => {
                    layout.worktree_key = worktree_key.map(str::to_owned);
                    if self
                        .target_dropped_project(&target, workspace_id, &remote, &layout)
                        .await
                    {
                        return Some(current);
                    }
                    return Some(
                        self.adopt_layout(&target, workspace_id, &remote, layout)
                            .await
                            .unwrap_or(current),
                    );
                }
                Some(_) => {
                    return Some(
                        self.wait_layout_for(
                            workspace_id,
                            worktree_key,
                            after_revision,
                            deadline - now,
                        )
                        .await,
                    );
                }
            }
        }
    }

    pub async fn write_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        base: impl Into<m::LayoutBase>,
        tabs: Vec<m::SharedTab>,
    ) -> Result<m::SharedLayout, LayoutPutError> {
        match self
            .write_stored_layout(workspace_id, worktree_key, base.into(), tabs)
            .await
        {
            Ok(mut layout) => {
                self.hide_closing(&mut layout.tabs).await;
                Ok(layout)
            }
            Err(LayoutPutError::Conflict(mut layout)) => {
                self.hide_closing(&mut layout.tabs).await;
                Err(LayoutPutError::Conflict(layout))
            }
            Err(error) => Err(error),
        }
    }

    async fn write_stored_layout(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        base: m::LayoutBase,
        tabs: Vec<m::SharedTab>,
    ) -> Result<m::SharedLayout, LayoutPutError> {
        let target = match self.ssh_target(workspace_id).await {
            Forwarded::Answer(target) => target,
            Forwarded::Local => {
                return self
                    .put_local_layout(workspace_id, worktree_key, base, tabs)
                    .await
            }
            Forwarded::Unlinked | Forwarded::Unreachable => {
                return Err(LayoutPutError::Unavailable)
            }
        };
        let remote = match self.target_workspace(&target, workspace_id).await {
            Forwarded::Answer(remote) => remote,
            Forwarded::Local => {
                return self
                    .put_local_layout(workspace_id, worktree_key, base, tabs)
                    .await
            }
            Forwarded::Unlinked | Forwarded::Unreachable => {
                return Err(LayoutPutError::Unavailable)
            }
        };
        // The base may still be the revision of another document kept here: comparing first makes the
        // target refuse it.
        if !self.is_compared(&target, &remote, workspace_id, worktree_key) {
            let read = Box::pin(self.forward_layout(workspace_id, worktree_key)).await;
            if matches!(read, Forwarded::Local) {
                return self
                    .put_local_layout(workspace_id, worktree_key, base, tabs)
                    .await;
            }
            if !self.is_compared(&target, &remote, workspace_id, worktree_key) {
                return Err(LayoutPutError::Unavailable);
            }
        }
        self.remember_ssh_worktree_key(&target, workspace_id, &remote, worktree_key);
        let mut sent = tabs.clone();
        self.to_target_ids(&target, &mut sent).await;
        let waiting: Vec<_> = self
            .close_intents()
            .await
            .into_iter()
            .filter(|intent| intent.host_id == target.view.host_id)
            .collect();
        if !waiting.is_empty() {
            let current = target
                .execute(Operation::LayoutGet {
                    workspace_id: remote.clone(),
                    worktree_key: worktree_key.map(str::to_owned),
                    worktree_folder: folder_of(workspace_id, worktree_key),
                    after_revision: None,
                })
                .await;
            let Ok(OperationResult::Layout(current)) = current else {
                return Err(LayoutPutError::Unavailable);
            };
            super::paired_close::restore_hidden(&mut sent, &current.tabs, &waiting);
        }
        let written = target
            .execute(Operation::LayoutPut {
                workspace_id: remote.clone(),
                worktree_key: worktree_key.map(str::to_owned),
                worktree_folder: folder_of(workspace_id, worktree_key),
                base_revision: base.revision,
                base_start_id: base.start_id.clone(),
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
                        self.put_local_layout(workspace_id, worktree_key, base, tabs)
                            .await
                    }
                    Forwarded::Unlinked | Forwarded::Unreachable | Forwarded::Answer(()) => {
                        Err(LayoutPutError::Unavailable)
                    }
                }
            }
        };
        layout.worktree_key = worktree_key.map(str::to_owned);
        // Adopting the empty answer of a dropped project would seed it again from the local copy.
        if conflict
            && self
                .target_dropped_project(&target, workspace_id, &remote, &layout)
                .await
        {
            return Err(LayoutPutError::Unavailable);
        }
        let layout = self
            .adopt_layout(&target, workspace_id, &remote, layout)
            .await
            .ok_or(LayoutPutError::Unavailable)?;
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

    /// Brings the view kept here while the target had no Ferryx to the target: its order seeds one
    /// that stores none. `held` is the revision a client bases its request on. Where that is the
    /// target's revision of a different view the answer is `Unlinked`, so the client reads afresh;
    /// this lasts until no poll parked on the view kept here can be left.
    async fn settle_plain_view(
        &self,
        target: &Target,
        remote_workspace: &str,
        workspace_id: &str,
        held: Option<u64>,
    ) -> Forwarded<()> {
        let key = plain_view_key(workspace_id);
        match self.plain_recorded(key.clone()).await {
            Ok(false) => return Forwarded::Answer(()),
            Ok(true) => {}
            Err(_) => return Forwarded::Unreachable,
        }
        let mut view = match target
            .execute(Operation::ViewGet {
                workspace_id: remote_workspace.to_owned(),
                after_revision: None,
            })
            .await
        {
            Ok(OperationResult::View(view)) => view,
            Ok(_) => return Forwarded::Unreachable,
            Err(error) => return target.failed(error),
        };
        let local = self.workspace_views.view(workspace_id).await;
        if view.worktree_order.is_empty() && !local.worktree_order.is_empty() {
            let seeded = target
                .execute(Operation::ViewPut {
                    workspace_id: remote_workspace.to_owned(),
                    base_revision: view.revision,
                    worktree_order: Some(local.worktree_order.clone()),
                    read: Vec::new(),
                })
                .await;
            match seeded {
                Ok(OperationResult::View(stored) | OperationResult::ViewConflict(stored)) => {
                    view = stored;
                }
                Ok(_) => return Forwarded::Unreachable,
                Err(error) => return target.failed(error),
            }
        }
        let is_same = view.worktree_order == local.worktree_order && view.marks == local.marks;
        if view.revision == local.revision && !is_same {
            let since = *self
                .ssh_documents
                .lock()
                .view_contacts
                .entry(workspace_id.to_owned())
                .or_insert_with(Instant::now);
            if since.elapsed() < VIEW_CONTACT_GRACE {
                return if held == Some(view.revision) {
                    Forwarded::Unlinked
                } else {
                    Forwarded::Answer(())
                };
            }
        }
        self.ssh_documents.lock().view_contacts.remove(workspace_id);
        self.drop_plain(key).await;
        Forwarded::Answer(())
    }

    async fn forward_view(
        &self,
        workspace_id: &str,
        after_revision: Option<u64>,
    ) -> Forwarded<m::WorkspaceView> {
        let target = match self.ssh_target(workspace_id).await {
            Forwarded::Answer(target) => target,
            Forwarded::Local => return Forwarded::Local,
            Forwarded::Unlinked => return Forwarded::Unlinked,
            Forwarded::Unreachable => return Forwarded::Unreachable,
        };
        let remote = match self.target_workspace(&target, workspace_id).await {
            Forwarded::Answer(remote) => remote,
            Forwarded::Local => return Forwarded::Local,
            Forwarded::Unlinked => return Forwarded::Unlinked,
            Forwarded::Unreachable => return Forwarded::Unreachable,
        };
        match self
            .settle_plain_view(&target, &remote, workspace_id, after_revision)
            .await
        {
            Forwarded::Answer(()) => {}
            Forwarded::Local => return Forwarded::Local,
            Forwarded::Unlinked => return Forwarded::Unlinked,
            Forwarded::Unreachable => return Forwarded::Unreachable,
        }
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

    /// The view the target last answered with; the one kept here is not the target's.
    fn last_view(&self, workspace_id: &str) -> Option<m::WorkspaceView> {
        self.ssh_documents.lock().views.get(workspace_id).cloned()
    }

    /// The view document a client reads now; `None` while what its owner holds is unknown.
    pub fn read_view<'a>(
        &'a self,
        workspace_id: &'a str,
    ) -> BoxFuture<'a, Option<m::WorkspaceView>> {
        Box::pin(async move {
            match self.forward_view(workspace_id, None).await {
                Forwarded::Answer(view) => Some(view),
                Forwarded::Local => {
                    self.probe_later(workspace_id);
                    let view = self.workspace_views.view(workspace_id).await;
                    if view.revision > 0 && crate::ssh::projects::is_remote(workspace_id) {
                        if let Err(error) = self.keep_plain(plain_view_key(workspace_id)).await {
                            tracing::warn!(error = %error.message, "Could not note a view kept for an SSH target");
                        }
                    }
                    Some(view)
                }
                Forwarded::Unreachable => self.last_view(workspace_id),
                Forwarded::Unlinked => {
                    self.probe_later(workspace_id);
                    None
                }
            }
        })
    }

    pub fn await_view<'a>(
        &'a self,
        workspace_id: &'a str,
        after_revision: u64,
        timeout: Duration,
    ) -> BoxFuture<'a, Option<m::WorkspaceView>> {
        Box::pin(async move {
            match self.forward_view(workspace_id, Some(after_revision)).await {
                Forwarded::Answer(view) => Some(view),
                Forwarded::Local => {
                    self.probe_later(workspace_id);
                    Some(
                        self.workspace_views
                            .wait_view(workspace_id, after_revision, timeout)
                            .await,
                    )
                }
                Forwarded::Unreachable => {
                    let last = self.last_view(workspace_id)?;
                    if last.revision != after_revision {
                        return Some(last);
                    }
                    // Nothing new can arrive from the target: park until the local document
                    // moves or the poll times out.
                    let local = self.workspace_views.view(workspace_id).await;
                    self.workspace_views
                        .wait_view(workspace_id, local.revision, timeout)
                        .await;
                    Some(last)
                }
                Forwarded::Unlinked => {
                    self.probe_later(workspace_id);
                    None
                }
            }
        })
    }

    /// Translates a paired host's layout change announcement into `workspace_layout_changed`
    /// events for any `ssh:` workspace forwarded to that host.
    pub(crate) fn announce_ssh_layout_change(
        &self,
        host_id: &str,
        change: Option<&crate::paired_host::fleet_watcher::PairedLayoutChange>,
    ) {
        let events = self
            .ssh_documents
            .lock()
            .layout_change_events(host_id, change);
        for event in events {
            let _ = self.remote_event_tx.send(event);
        }
    }

    /// Tells windows to read `workspace_id` again once its SSH machine has been linked.
    pub(super) fn announce_ssh_workspace_read_again(&self, workspace_id: &str) {
        let _ = self.remote_event_tx.send(
            super::pane_continuity::announce::workspace_layout_changed_event(workspace_id, None, 0),
        );
    }

    pub fn write_view<'a>(
        &'a self,
        workspace_id: &'a str,
        base_revision: u64,
        worktree_order: Option<Vec<String>>,
        read: Vec<m::PaneMarkRead>,
    ) -> BoxFuture<'a, Result<m::WorkspaceView, ViewPutError>> {
        Box::pin(async move {
            let local = |order, read| self.put_local_view(workspace_id, base_revision, order, read);
            let target = match self.ssh_target(workspace_id).await {
                Forwarded::Answer(target) => target,
                Forwarded::Local => return local(worktree_order, read).await,
                Forwarded::Unlinked | Forwarded::Unreachable => {
                    return Err(ViewPutError::Unavailable)
                }
            };
            if !m::validate_workspace_view_put(worktree_order.as_deref(), &read) {
                return Err(ViewPutError::Invalid);
            }
            let remote = match self.target_workspace(&target, workspace_id).await {
                Forwarded::Answer(remote) => remote,
                Forwarded::Local => return local(worktree_order, read).await,
                Forwarded::Unlinked | Forwarded::Unreachable => {
                    return Err(ViewPutError::Unavailable)
                }
            };
            match self
                .settle_plain_view(&target, &remote, workspace_id, Some(base_revision))
                .await
            {
                Forwarded::Answer(()) => {}
                Forwarded::Local => return local(worktree_order, read).await,
                Forwarded::Unlinked | Forwarded::Unreachable => {
                    return Err(ViewPutError::Unavailable)
                }
            }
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
                Ok(OperationResult::ViewConflict(view)) => Err(ViewPutError::Conflict(
                    self.remember_view(workspace_id, view),
                )),
                Ok(_) => Err(ViewPutError::Unavailable),
                Err(error) => match target.failed::<()>(error) {
                    Forwarded::Local => local(worktree_order, read).await,
                    Forwarded::Unlinked | Forwarded::Unreachable | Forwarded::Answer(()) => {
                        Err(ViewPutError::Unavailable)
                    }
                },
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::SshDocuments;
    use crate::paired_host::fleet_watcher::PairedLayoutChange;
    use crate::ssh::runtime::RemotePlatform;
    use ferryx_foundation::worktree_naming::worktree_layout_key;

    #[test]
    fn ssh_layout_change_events_translate_target_changes_and_reconnects() {
        let ssh_ws = "ssh:0123456789abcdef";
        let unmapped_ws = "ssh:fedcba9876543210";
        let other_ws = "ssh:1111222233334444";
        let mut documents = SshDocuments::default();
        documents.link_workspace(ssh_ws, "host-a", 1, "/srv/repo", RemotePlatform::Posix);
        documents.workspaces.insert(
            ("host-a".to_owned(), 1, ssh_ws.to_owned()),
            "remote-ws-1".to_owned(),
        );
        documents.link_workspace(
            unmapped_ws,
            "host-a",
            1,
            "/srv/unmapped",
            RemotePlatform::Posix,
        );
        documents.link_workspace(other_ws, "host-b", 1, "/srv/repo", RemotePlatform::Posix);
        documents.workspaces.insert(
            ("host-b".to_owned(), 1, other_ws.to_owned()),
            "remote-ws-1".to_owned(),
        );

        let direct = documents.layout_change_events(
            "host-a",
            Some(&PairedLayoutChange {
                workspace_id: "remote-ws-1".to_owned(),
                worktree_key: Some("main".to_owned()),
                revision: 7,
            }),
        );
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].event, "workspace_layout_changed");
        assert_eq!(
            direct[0].payload,
            serde_json::json!({
                "workspaceId": ssh_ws,
                "worktreeKey": "main",
                "revision": "7",
            })
        );

        // An unknown `ext:` worktree key falls back to `null` so parked worktrees catch up.
        let unknown_ext = documents.layout_change_events(
            "host-a",
            Some(&PairedLayoutChange {
                workspace_id: "remote-ws-1".to_owned(),
                worktree_key: Some("ext:deadbeef".to_owned()),
                revision: 8,
            }),
        );
        assert_eq!(unknown_ext.len(), 1);
        assert_eq!(
            unknown_ext[0].payload,
            serde_json::json!({
                "workspaceId": ssh_ws,
                "worktreeKey": null,
                "revision": "8",
            })
        );

        // A stream reconnect (`None`) wakes every `ssh:` workspace linked to that host, including
        // one that has not yet resolved its remote workspace id.
        let reconnect = documents.layout_change_events("host-a", None);
        assert_eq!(reconnect.len(), 2);
        assert_eq!(
            reconnect[0].payload,
            serde_json::json!({
                "workspaceId": ssh_ws,
                "worktreeKey": null,
                "revision": "0",
            })
        );
        assert_eq!(
            reconnect[1].payload,
            serde_json::json!({
                "workspaceId": unmapped_ws,
                "worktreeKey": null,
                "revision": "0",
            })
        );

        // Forgetting a workspace stops further announcements for it.
        documents.forget_workspace(ssh_ws);
        assert!(documents
            .layout_change_events(
                "host-a",
                Some(&PairedLayoutChange {
                    workspace_id: "remote-ws-1".to_owned(),
                    worktree_key: Some("main".to_owned()),
                    revision: 9,
                }),
            )
            .is_empty());
    }

    #[test]
    fn ssh_layout_change_events_translate_target_wt_and_remembered_ext_keys() {
        let ssh_ws = "ssh:0123456789abcdef";
        let mut documents = SshDocuments::default();
        documents.link_workspace(ssh_ws, "host-a", 1, "/srv/repo", RemotePlatform::Posix);
        documents.workspaces.insert(
            ("host-a".to_owned(), 1, ssh_ws.to_owned()),
            "remote-ws-1".to_owned(),
        );

        // A worktree the target created itself is announced as `wt:<slug>`, which this desktop
        // names by the `ext:<digest>` of its path under the target's folder once known.
        let expected_target_wt =
            worktree_layout_key("/srv/repo/.ferryx-worktrees/remote-ws-1/feat", ssh_ws);
        assert!(expected_target_wt.starts_with("ext:"));
        documents.remember_wire_worktree_key(
            ssh_ws,
            "remote-ws-1",
            "/srv/repo",
            RemotePlatform::Posix,
            Some(&expected_target_wt),
        );
        let target_wt_change = PairedLayoutChange {
            workspace_id: "remote-ws-1".to_owned(),
            worktree_key: Some("wt:feat".to_owned()),
            revision: 3,
        };
        let target_wt = documents.layout_change_events("host-a", Some(&target_wt_change));
        assert_eq!(target_wt.len(), 1);
        assert_eq!(
            target_wt[0].payload,
            serde_json::json!({
                "workspaceId": ssh_ws,
                "worktreeKey": expected_target_wt,
                "revision": "3",
            })
        );

        // Forgetting a deleted worktree drops its remembered key.
        documents.forget_worktree(ssh_ws, &expected_target_wt);
        let forgotten = documents.layout_change_events("host-a", Some(&target_wt_change));
        assert_eq!(forgotten[0].payload["worktreeKey"], serde_json::Value::Null);

        // A desktop-owned `wt:feat` forwarded to the target lives under the `ext:<digest>` of the
        // `ssh-<id>` folder; remembering it translates that `ext:` back to `wt:feat`.
        documents.remember_wire_worktree_key(
            ssh_ws,
            "remote-ws-1",
            "/srv/repo",
            RemotePlatform::Posix,
            Some("wt:feat"),
        );
        let desktop_wt_wire = worktree_layout_key(
            "/srv/repo/.ferryx-worktrees/ssh-0123456789ab/feat",
            "remote-ws-1",
        );
        assert!(desktop_wt_wire.starts_with("ext:"));
        let desktop_wt = documents.layout_change_events(
            "host-a",
            Some(&PairedLayoutChange {
                workspace_id: "remote-ws-1".to_owned(),
                worktree_key: Some(desktop_wt_wire),
                revision: 4,
            }),
        );
        assert_eq!(desktop_wt.len(), 1);
        assert_eq!(
            desktop_wt[0].payload,
            serde_json::json!({
                "workspaceId": ssh_ws,
                "worktreeKey": "wt:feat",
                "revision": "4",
            })
        );

        // A directly forwarded external worktree `ext:<digest>` re-reads only itself.
        let external = "ext:0123456789abcdef";
        documents.remember_wire_worktree_key(
            ssh_ws,
            "remote-ws-1",
            "/srv/repo",
            RemotePlatform::Posix,
            Some(external),
        );
        let external_ev = documents.layout_change_events(
            "host-a",
            Some(&PairedLayoutChange {
                workspace_id: "remote-ws-1".to_owned(),
                worktree_key: Some(external.to_owned()),
                revision: 5,
            }),
        );
        assert_eq!(external_ev.len(), 1);
        assert_eq!(
            external_ev[0].payload,
            serde_json::json!({
                "workspaceId": ssh_ws,
                "worktreeKey": external,
                "revision": "5",
            })
        );

        // A symlinked saved repo root computes a different digest than the real-path key the
        // desktop knows, so a target `wt:` falls back to `null` rather than naming a missed key.
        let mut symlinked = SshDocuments::default();
        symlinked.link_workspace(ssh_ws, "host-a", 1, "/home/u/repo", RemotePlatform::Posix);
        symlinked.workspaces.insert(
            ("host-a".to_owned(), 1, ssh_ws.to_owned()),
            "remote-ws-1".to_owned(),
        );
        let real_target_wt =
            worktree_layout_key("/data/repo/.ferryx-worktrees/remote-ws-1/feat", ssh_ws);
        symlinked.remember_wire_worktree_key(
            ssh_ws,
            "remote-ws-1",
            "/home/u/repo",
            RemotePlatform::Posix,
            Some(&real_target_wt),
        );
        let fallback = symlinked.layout_change_events(
            "host-a",
            Some(&PairedLayoutChange {
                workspace_id: "remote-ws-1".to_owned(),
                worktree_key: Some("wt:feat".to_owned()),
                revision: 6,
            }),
        );
        assert_eq!(fallback.len(), 1);
        assert_eq!(
            fallback[0].payload,
            serde_json::json!({
                "workspaceId": ssh_ws,
                "worktreeKey": null,
                "revision": "6",
            })
        );
    }

    #[test]
    fn ssh_layout_change_events_drop_stale_host_links_and_old_generations() {
        let ssh_ws = "ssh:0123456789abcdef";
        let mut documents = SshDocuments::default();
        documents.link_workspace(ssh_ws, "host-old", 1, "/srv/repo", RemotePlatform::Posix);
        documents.workspaces.insert(
            ("host-old".to_owned(), 1, ssh_ws.to_owned()),
            "remote-old".to_owned(),
        );

        // Relinking the SSH workspace to another host drops the stale host entry.
        documents.link_workspace(ssh_ws, "host-new", 2, "/srv/repo", RemotePlatform::Posix);
        documents.workspaces.insert(
            ("host-new".to_owned(), 2, ssh_ws.to_owned()),
            "remote-new".to_owned(),
        );
        assert!(documents.layout_change_events("host-old", None).is_empty());
        assert!(documents
            .layout_change_events(
                "host-old",
                Some(&PairedLayoutChange {
                    workspace_id: "remote-old".to_owned(),
                    worktree_key: Some("main".to_owned()),
                    revision: 2,
                }),
            )
            .is_empty());

        // An older generation entry left in `workspaces` for the same host is skipped.
        documents.workspaces.insert(
            ("host-new".to_owned(), 1, ssh_ws.to_owned()),
            "remote-stale-gen".to_owned(),
        );
        assert!(documents
            .layout_change_events(
                "host-new",
                Some(&PairedLayoutChange {
                    workspace_id: "remote-stale-gen".to_owned(),
                    worktree_key: Some("main".to_owned()),
                    revision: 3,
                }),
            )
            .is_empty());
        let current = documents.layout_change_events(
            "host-new",
            Some(&PairedLayoutChange {
                workspace_id: "remote-new".to_owned(),
                worktree_key: Some("main".to_owned()),
                revision: 4,
            }),
        );
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].payload["workspaceId"], ssh_ws);
    }
}
