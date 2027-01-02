#[path = "workspace_watcher.rs"]
pub mod workspace_watcher;
use crate::remote::{
    machine_protocol::Availability,
    workspace_catalog::{self, Catalog, CatalogRow},
};
use crate::worktree::{WorkspaceRegistry, WorktreeManager};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// First delay before an unreadable catalog is loaded again; it doubles up to the cap.
const CATALOG_RELOAD_BACKOFF_MIN: Duration = Duration::from_millis(250);
const CATALOG_RELOAD_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Internal invalidation only; A12 owns any future authenticated stream projection.
#[derive(Clone, Debug)]
pub struct WorktreeCommittedChange {
    pub workspace_id: String,
    pub removed: bool,
    pub revision: crate::scoped_contracts::Epoch,
}

/// File-metadata stamp used by [`ProjectInventoryCache`] to validate cached repo probes without
/// spawning `git rev-parse`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    pub is_dir: bool,
    mtime: Option<std::time::SystemTime>,
}

impl FsStamp {
    pub fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            len: meta.len(),
            is_dir: meta.is_dir(),
            mtime: meta.modified().ok(),
        })
    }
}

/// Stat fingerprint of a workspace root and its Git metadata files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectProbeFingerprint {
    pub root: Option<FsStamp>,
    pub dot_git: Option<FsStamp>,
    pub head: Option<FsStamp>,
    pub resolved_ref_path: Option<PathBuf>,
    pub resolved_ref: Option<FsStamp>,
    pub packed_refs: Option<FsStamp>,
    pub config: Option<FsStamp>,
}

#[derive(Clone, Debug)]
struct CachedProjectProbe {
    fingerprint: ProjectProbeFingerprint,
    project: crate::remote::machine_protocol::Project,
}

type InflightInventoryRx =
    tokio::sync::watch::Receiver<Option<Result<crate::remote::machine_protocol::Projects, String>>>;

/// Daemon-wide stat-fingerprinted project probe cache + singleflight coalescer for
/// `event_projects` / `project_inventory`.
#[derive(Default)]
pub struct ProjectInventoryCache {
    entries: parking_lot::Mutex<std::collections::HashMap<PathBuf, CachedProjectProbe>>,
    inflight: parking_lot::Mutex<std::collections::HashMap<(u64, u8), InflightInventoryRx>>,
}

pub struct InflightInventoryLeader {
    cache: std::sync::Arc<ProjectInventoryCache>,
    key: (u64, u8),
    tx: Option<
        tokio::sync::watch::Sender<
            Option<Result<crate::remote::machine_protocol::Projects, String>>,
        >,
    >,
}

impl InflightInventoryLeader {
    pub fn finish(mut self, result: Result<crate::remote::machine_protocol::Projects, String>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
        self.cache.inflight.lock().remove(&self.key);
    }
}

impl Drop for InflightInventoryLeader {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(Err("MACHINE_SERVICE_UNAVAILABLE".into())));
        }
        self.cache.inflight.lock().remove(&self.key);
    }
}

pub enum SingleflightSlot {
    Lead(InflightInventoryLeader),
    Wait(InflightInventoryRx),
}

impl ProjectInventoryCache {
    pub fn get(
        &self,
        root: &Path,
        fingerprint: &ProjectProbeFingerprint,
    ) -> Option<crate::remote::machine_protocol::Project> {
        let entries = self.entries.lock();
        entries
            .get(root)
            .filter(|cached| &cached.fingerprint == fingerprint)
            .map(|cached| cached.project.clone())
    }

    pub fn insert(
        &self,
        root: PathBuf,
        fingerprint: ProjectProbeFingerprint,
        project: crate::remote::machine_protocol::Project,
    ) {
        let mut entries = self.entries.lock();
        if entries.len() >= 512 && !entries.contains_key(&root) {
            entries.clear();
        }
        entries.insert(
            root,
            CachedProjectProbe {
                fingerprint,
                project,
            },
        );
    }

    pub fn enter_singleflight(
        self: &std::sync::Arc<Self>,
        revision: u64,
        scope_key: u8,
    ) -> SingleflightSlot {
        let key = (revision, scope_key);
        let mut inflight = self.inflight.lock();
        if let Some(rx) = inflight.get(&key) {
            return SingleflightSlot::Wait(rx.clone());
        }
        let (tx, rx) = tokio::sync::watch::channel(None);
        inflight.insert(key, rx);
        SingleflightSlot::Lead(InflightInventoryLeader {
            cache: std::sync::Arc::clone(self),
            key,
            tx: Some(tx),
        })
    }
}

/// Returns `true` only when `path` is strictly nested inside an ephemeral OS temporary directory
/// (never `/Volumes/...` or `$HOME/...`). Used to safely prune dead temp workspaces on boot
/// without ever touching unmounted external drives or user project folders.
pub fn is_ephemeral_temp_root(path: &Path) -> bool {
    let mut temp_roots: Vec<PathBuf> = Vec::new();
    let sys_temp = std::env::temp_dir();
    temp_roots.push(sys_temp.clone());
    if let Ok(canon) = fs::canonicalize(&sys_temp) {
        temp_roots.push(canon);
    }
    #[cfg(unix)]
    {
        temp_roots.push(PathBuf::from("/tmp"));
        temp_roots.push(PathBuf::from("/private/tmp"));
        temp_roots.push(PathBuf::from("/private/var/folders"));
        temp_roots.push(PathBuf::from("/var/folders"));
    }
    temp_roots
        .iter()
        .any(|base| path != base && path.starts_with(base))
}

/// Shared admission gate for daemon registry mutations and validated PTY spawn.
pub struct DaemonWorkspaceService {
    pub machine_events: std::sync::Arc<crate::remote::machine_events::MachineEvents>,
    pub registry: WorkspaceRegistry,
    pub mutation_gate: parking_lot::Mutex<()>,
    pub catalog: parking_lot::Mutex<Result<Catalog, String>>,
    /// While `catalog` is an error: when the file may be loaded again, and the delay after that.
    catalog_reload: parking_lot::Mutex<Option<(Instant, Duration)>>,
    pub catalog_path: PathBuf,
    pub sidebar: super::sidebar_snapshot::SidebarSnapshotStore,
    worktree_gates: parking_lot::Mutex<
        std::collections::HashMap<String, std::sync::Weak<parking_lot::RwLock<()>>>,
    >,
    pub journal: crate::remote::machine_operation_journal::MachineOperationJournal,
    worktree_changes: tokio::sync::broadcast::Sender<WorktreeCommittedChange>,

    pub project_reads: std::sync::Arc<tokio::sync::Semaphore>,
    pub project_mutations: std::sync::Arc<tokio::sync::Semaphore>,
    /// Dedicated lightweight admission pool for in-memory/SQLite session reads
    /// (`GET /api/v1/sessions*`) so heavy Git inventory scans never starve pane attaches.
    pub session_reads: std::sync::Arc<tokio::sync::Semaphore>,
    /// Shared stat-fingerprinted project probe cache + singleflight coalescer.
    pub project_inventory_cache: std::sync::Arc<ProjectInventoryCache>,
    /// Set by [`Self::load`] while catalog rows still carry their persisted availability.
    boot_scan_pending: std::sync::atomic::AtomicBool,
    /// Becomes true once no row is waiting for the boot scan.
    boot_scanned: tokio::sync::watch::Sender<bool>,
    #[cfg(any(test, feature = "test-support"))]
    pub transaction_probe: TransactionProbe,
}

#[cfg(any(test, feature = "test-support"))]
pub type TransactionProbe = parking_lot::RwLock<Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>>>;

/// Availability of one catalog row from its root on disk, and the manager to publish in the
/// mirror registry when the row is mirror-exposed and ready. Probes `git rev-parse` when a
/// mirror row holds its own `.git`, so it is blocking work.
fn probe_catalog_row(row: &CatalogRow) -> (Availability, Option<WorktreeManager>) {
    match fs::metadata(&row.repo_root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Availability::Missing, None),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            (Availability::PermissionDenied, None)
        }
        Err(_) => (Availability::Invalid, None),
        Ok(metadata) if !metadata.is_dir() => (Availability::Invalid, None),
        Ok(_) if !row.mirror_exposed => match fs::read_dir(&row.repo_root) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                (Availability::PermissionDenied, None)
            }
            Err(_) => (Availability::Invalid, None),
            Ok(_) if fs::canonicalize(&row.repo_root).ok().as_ref() == Some(&row.repo_root) => {
                (Availability::Ready, None)
            }
            Ok(_) => (Availability::Invalid, None),
        },
        Ok(_) => match WorktreeManager::try_new(&row.repo_root) {
            Ok(manager) if manager.repo_root() == row.repo_root => {
                (Availability::Ready, Some(manager))
            }
            _ => (Availability::Invalid, None),
        },
    }
}

impl DaemonWorkspaceService {
    /// Loads the catalog and resolves every row before returning (restart and test
    /// constructors). The daemon boot calls [`Self::load`] instead and runs
    /// [`Self::resolve_boot_availability`] once its listener is bound.
    pub fn new(registry: WorkspaceRegistry, catalog_path: PathBuf) -> Self {
        let service = Self::load(registry, catalog_path);
        service.resolve_boot_availability();
        service
    }

    /// Loads the catalog without probing any workspace root: rows keep the availability they
    /// were last persisted with until [`Self::resolve_boot_availability`] runs. Mirror rows last
    /// persisted Ready are published at once with unprobed managers, so the remote project list
    /// during the scan is the one the daemon served before it stopped; the scan withdraws those
    /// that no longer resolve. Requests in between resolve managers from the catalog row
    /// (`worktree_manager`), and inventory reads probe roots themselves.
    pub fn load(registry: WorkspaceRegistry, catalog_path: PathBuf) -> Self {
        let journal = crate::remote::machine_operation_journal::MachineOperationJournal::open(
            catalog_path.with_file_name("machine-operations.v1.json"),
        );
        let catalog = Self::read_catalog(&catalog_path, &journal);
        let boot_scan_pending = catalog.as_ref().is_ok_and(|c| !c.workspaces.is_empty());
        if let Ok(c) = &catalog {
            for (id, row) in &c.workspaces {
                if row.mirror_exposed && row.availability == Availability::Ready {
                    let manager = WorktreeManager::from_catalog_root(row.repo_root.clone());
                    registry.publish(id.clone(), manager);
                }
            }
        }
        Self {
            boot_scan_pending: std::sync::atomic::AtomicBool::new(boot_scan_pending),
            boot_scanned: tokio::sync::watch::channel(!boot_scan_pending).0,
            machine_events: std::sync::Arc::new(Default::default()),
            journal,
            sidebar: super::sidebar_snapshot::SidebarSnapshotStore::load(
                catalog_path.with_file_name("desktop-sidebar.v1.json"),
            ),
            worktree_changes: tokio::sync::broadcast::channel(64).0,

            project_reads: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
            project_mutations: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
            session_reads: std::sync::Arc::new(tokio::sync::Semaphore::new(32)),
            project_inventory_cache: std::sync::Arc::new(ProjectInventoryCache::default()),
            #[cfg(any(test, feature = "test-support"))]
            transaction_probe: parking_lot::RwLock::new(None),
            registry,
            mutation_gate: parking_lot::Mutex::new(()),
            catalog: parking_lot::Mutex::new(catalog),
            catalog_reload: parking_lot::Mutex::new(None),
            catalog_path,
            worktree_gates: parking_lot::Mutex::new(Default::default()),
        }
    }

    /// The committed catalog file, with a transaction it still names settled through the
    /// journal exactly as a daemon start settles it.
    fn read_catalog(
        catalog_path: &Path,
        journal: &crate::remote::machine_operation_journal::MachineOperationJournal,
    ) -> Result<Catalog, String> {
        let mut catalog = workspace_catalog::load(catalog_path)?;
        if let Some(receipt) = &catalog.transaction {
            journal.recover_catalog(receipt)?;
        }
        // Pin legacy bare-digest entries in memory at the loaded revision so unchanged reads
        // require no disk write and pre-read unrelated catalog bumps never shift legacy baselines.
        catalog.pin_legacy_worktree_observations();
        Ok(catalog)
    }

    /// The catalog, loaded again from its file when a failed open or write left it unavailable.
    ///
    /// A write whose outcome is unknown (a full disk, an I/O error, a failed directory sync)
    /// fences the catalog so the failing call publishes nothing. The file is the store of record
    /// and is replaced atomically, so reading it back yields what a daemon restart would load:
    /// the fence lifts as soon as the file can be read, and mirror rows it holds are published
    /// the way [`Self::load`] publishes them. While it stays unreadable the load is retried with
    /// backoff instead of on every call.
    fn catalog_state(&self) -> parking_lot::MutexGuard<'_, Result<Catalog, String>> {
        let mut state = self.catalog.lock();
        if state.is_err() {
            let mut reload = self.catalog_reload.lock();
            let now = Instant::now();
            if reload.is_none_or(|(at, _)| now >= at) {
                match Self::read_catalog(&self.catalog_path, &self.journal) {
                    Ok(catalog) => {
                        for (id, row) in &catalog.workspaces {
                            if row.mirror_exposed
                                && row.availability == Availability::Ready
                                && !self.registry.contains(id)
                            {
                                let manager =
                                    WorktreeManager::from_catalog_root(row.repo_root.clone());
                                self.registry.publish(id.clone(), manager);
                            }
                        }
                        tracing::info!(
                            path = %self.catalog_path.display(),
                            "machine workspace catalog recovered"
                        );
                        *state = Ok(catalog);
                        *reload = None;
                    }
                    Err(error) => {
                        let delay = reload.map_or(CATALOG_RELOAD_BACKOFF_MIN, |(_, delay)| {
                            delay.saturating_mul(2).min(CATALOG_RELOAD_BACKOFF_MAX)
                        });
                        tracing::warn!(%error, ?delay, "machine workspace catalog is still unreadable");
                        *reload = Some((now + delay, delay));
                    }
                }
            }
        }
        state
    }
    /// Whether [`Self::resolve_boot_availability`] still has rows to resolve.
    pub fn boot_scan_pending(&self) -> bool {
        self.boot_scan_pending
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Returns once the boot scan has resolved every row it was going to.
    pub async fn boot_scan_finished(&self) {
        // The sender lives as long as `self`, so the wait cannot fail.
        let _ = self.boot_scanned.subscribe().wait_for(|done| *done).await;
    }

    /// Probes every catalog row loaded by [`Self::load`] once and applies each result as it
    /// lands. Probes hold no lock; a result is applied under the mutation gate only while the
    /// row is still the one probed, so a registration or removal that raced the scan wins, and
    /// a workspace already published for the probed root is left alone. Only mirror-exposed rows
    /// reach the legacy mirror registry, and a mirror row [`Self::load`] published that no
    /// longer resolves is withdrawn from it. Blocking: call it through `run_blocking`.
    pub fn resolve_boot_availability(&self) {
        if !self
            .boot_scan_pending
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        // Sent on every way out, so a waiter is not left behind by a scan that gave up.
        struct Finished<'a>(&'a tokio::sync::watch::Sender<bool>);
        impl Drop for Finished<'_> {
            fn drop(&mut self) {
                self.0.send_replace(true);
            }
        }
        let _finished = Finished(&self.boot_scanned);
        let rows: Vec<(String, CatalogRow)> = match &*self.catalog_state() {
            Ok(catalog) => catalog
                .workspaces
                .iter()
                .map(|(id, row)| (id.clone(), row.clone()))
                .collect(),
            Err(_) => return,
        };
        let started = std::time::Instant::now();
        let (mut ready, mut unavailable, mut pruned_temp) = (0usize, 0usize, 0usize);
        let live_session_workspaces: std::collections::HashSet<String> = self
            .journal
            .sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.exit.is_none() && s.session.running)
            .map(|s| s.session.workspace_id)
            .collect();
        let mut temp_removals: Vec<(String, PathBuf)> = Vec::new();
        for (id, probed) in rows {
            let (availability, manager) = probe_catalog_row(&probed);
            let _gate = self.mutation_gate.lock();
            {
                let mut state = self.catalog_state();
                let Ok(catalog) = state.as_mut() else {
                    return;
                };
                let Some(row) = catalog.workspaces.get_mut(&id) else {
                    continue;
                };
                if row.repo_root != probed.repo_root || row.mirror_exposed != probed.mirror_exposed
                {
                    continue;
                }
                if availability == Availability::Missing
                    && !row.mirror_exposed
                    && catalog
                        .ownership
                        .get(&id)
                        .is_some_and(|owner| owner.machine && !owner.desktop && !owner.legacy)
                    && is_ephemeral_temp_root(&row.repo_root)
                    && !live_session_workspaces.contains(&id)
                {
                    temp_removals.push((id.clone(), row.repo_root.clone()));
                    continue;
                }
                if availability == Availability::Ready {
                    ready += 1;
                } else {
                    unavailable += 1;
                }
                row.availability = availability;
            }
            match manager {
                Some(manager) if !self.registry.contains(&id) => {
                    self.registry.publish(id, manager);
                }
                Some(_) => {}
                None if probed.mirror_exposed
                    && self
                        .registry
                        .manager(&id)
                        .is_ok_and(|published| published.repo_root() == probed.repo_root) =>
                {
                    self.registry.unregister(&id);
                }
                None => {}
            }
        }
        if !temp_removals.is_empty() {
            let _gate = self.mutation_gate.lock();
            let mut state = self.catalog_state();
            if let Ok(catalog) = state.as_mut() {
                let mut candidate = catalog.clone();
                let mut removed_any = false;
                let mut max_removed_wt_rev = 0u64;
                for (id, expected_root) in temp_removals {
                    if candidate
                        .workspaces
                        .get(&id)
                        .is_some_and(|row| row.repo_root == expected_root)
                    {
                        candidate.workspaces.remove(&id);
                        candidate.ownership.remove(&id);
                        if let Some(raw) = candidate.worktree_observations.remove(&id) {
                            if let Some(rev) =
                                workspace_catalog::parse_worktree_observation(&raw).0
                            {
                                max_removed_wt_rev = max_removed_wt_rev.max(rev.0);
                            }
                        }
                        pruned_temp += 1;
                        removed_any = true;
                    }
                }
                if removed_any {
                    if let Some(next_rev) = candidate.revision.0.checked_add(1) {
                        candidate.revision.0 = next_rev.max(max_removed_wt_rev);
                        if workspace_catalog::persist(&self.catalog_path, &candidate).is_ok() {
                            *catalog = candidate;
                        }
                    }
                }
            }
        }
        tracing::info!(
            ready,
            unavailable,
            pruned_temp,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Boot workspace scan resolved the catalog"
        );
    }

    pub fn subscribe_worktree_changes(
        &self,
    ) -> tokio::sync::broadcast::Receiver<WorktreeCommittedChange> {
        self.worktree_changes.subscribe()
    }
    pub fn observe_worktrees(
        &self,
        workspace: &str,
        digest: String,
        deadline: std::time::Instant,
    ) -> Result<crate::scoped_contracts::Epoch, String> {
        let _publication = self
            .mutation_gate
            .try_lock_until(deadline)
            .ok_or("TIMEOUT")?;
        let mut catalog = self.catalog()?;
        if !catalog.workspaces.contains_key(workspace)
            && !catalog
                .desktop_local_projects
                .iter()
                .flatten()
                .any(|member| member.workspace_id == workspace)
        {
            return Err("PROJECT_NOT_FOUND".into());
        }
        let (stored_rev, stored_digest) = catalog
            .worktree_observations
            .get(workspace)
            .map(|raw| workspace_catalog::parse_worktree_observation(raw))
            .map_or((None, None), |(rev, d)| (rev, Some(d)));

        let (next_rev, needs_persist, digest_changed) = match (stored_rev, stored_digest) {
            // Unchanged observation (including in-memory pinned legacy entries): pure read, no disk I/O.
            (Some(rev), Some(prev)) if prev == digest => (rev, false, false),
            (None, Some(prev)) if prev == digest => (catalog.revision, false, false),
            // Missing baseline or changed Git/dirty state: advance ONLY this workspace's
            // per-workspace worktree revision without bumping machine-wide `catalog.revision`.
            (Some(rev), _) => {
                let next = crate::scoped_contracts::Epoch(
                    rev.0
                        .max(catalog.revision.0)
                        .checked_add(1)
                        .ok_or("CAPACITY_EXCEEDED")?,
                );
                (next, true, true)
            }
            (None, _) => {
                let next = crate::scoped_contracts::Epoch(
                    catalog
                        .revision
                        .0
                        .checked_add(1)
                        .ok_or("CAPACITY_EXCEEDED")?,
                );
                (next, true, true)
            }
        };
        if needs_persist {
            catalog.worktree_observations.insert(
                workspace.into(),
                workspace_catalog::encode_worktree_observation(next_rev, &digest),
            );
            if workspace_catalog::persist(&self.catalog_path, &catalog).is_err() {
                *self.catalog.lock() = Err("MACHINE_SERVICE_UNAVAILABLE".into());
                return Err("OPERATION_OUTCOME_UNKNOWN".into());
            }
            *self.catalog.lock() = Ok(catalog);
            if digest_changed {
                self.registry.bump_revision();
            }
        }
        Ok(next_rev)
    }
    pub fn worktree_committed(
        &self,
        workspace: &str,
        removed: bool,
        revision: crate::scoped_contracts::Epoch,
        worktree: &crate::remote::machine_protocol::Worktree,
    ) {
        self.machine_events.publish_revision(
            revision.0,
            if removed {
                "worktreeRemoved"
            } else {
                "worktreeCreated"
            },
            Some(workspace),
            None,
            serde_json::json!(worktree),
        );
        self.registry.bump_revision();
        // No receivers is normal until an inventory consumer subscribes.
        let _ = self.worktree_changes.send(WorktreeCommittedChange {
            workspace_id: workspace.into(),
            removed,
            revision,
        });
    }
    pub fn worktree_gate(&self, workspace: &str) -> std::sync::Arc<parking_lot::RwLock<()>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(probe) = self.transaction_probe.read().clone() {
            probe("workspaceGateRequested");
        }
        let mut gates = self.worktree_gates.lock();
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(workspace).and_then(std::sync::Weak::upgrade) {
            return gate;
        }
        let gate = std::sync::Arc::new(parking_lot::RwLock::new(()));
        gates.insert(workspace.to_owned(), std::sync::Arc::downgrade(&gate));
        gate
    }

    /// Resolve from the durable authority without exposing machine roots in the mirror registry.
    pub fn worktree_manager(
        &self,
        workspace: &str,
        mirror: bool,
    ) -> Result<WorktreeManager, String> {
        WorkspaceRegistry::validate_workspace_id(workspace).map_err(|_| "INVALID_REQUEST")?;
        let catalog = self.catalog()?;
        let saved;
        let row = if let Some(row) = catalog.workspaces.get(workspace) {
            row
        } else {
            if mirror {
                return Err("PROJECT_NOT_FOUND".into());
            }
            let member = catalog
                .desktop_local_projects
                .iter()
                .flatten()
                .find(|member| member.workspace_id == workspace)
                .ok_or("PROJECT_NOT_FOUND")?;
            saved = CatalogRow {
                repo_root: member.repo_root.clone(),
                mirror_exposed: false,
                availability: Availability::Invalid,
                internal: false,
            };
            &saved
        };
        if mirror && !row.mirror_exposed {
            return Err("MACHINE_ACCESS_REQUIRED".into());
        }
        if fs::canonicalize(&row.repo_root).ok().as_ref() != Some(&row.repo_root) {
            return Err("INVALID_PATH".into());
        }
        if let Ok(manager) = self.registry.manager(workspace) {
            if manager.repo_root() == row.repo_root {
                return Ok(manager);
            }
        }
        let manager = WorktreeManager::try_new(&row.repo_root).map_err(|_| "INVALID_PATH")?;
        if manager.repo_root() != row.repo_root {
            return Err("INVALID_PATH".into());
        }
        Ok(manager)
    }

    /// Whether `workspace_id` is already registered at `canonical` exactly as `register`
    /// would leave it, decided without the gates or a `git` subprocess.
    /// The catalog guard is held across the registry read because `register` and
    /// `unregister` publish both under it, so the answer is one consistent state.
    fn registered_unchanged(&self, workspace_id: &str, canonical: &Path) -> bool {
        let state = self.catalog_state();
        let Ok(catalog) = state.as_ref() else {
            return false;
        };
        if crate::worktree::is_internal_workspace_id(workspace_id) {
            return catalog
                .workspaces
                .get(workspace_id)
                .is_some_and(|row| row.repo_root == canonical && !row.mirror_exposed);
        }
        catalog
            .workspaces
            .get(workspace_id)
            .is_some_and(|row| row.repo_root == canonical && row.mirror_exposed)
            && self
                .registry
                .manager(workspace_id)
                .is_ok_and(|manager| manager.repo_root() == canonical)
    }

    pub fn register(&self, workspace_id: &str, repo_root: &str) -> Result<(), String> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(probe) = self.transaction_probe.read().clone() {
            probe("registerWorkspace");
        }
        let gate_key = workspace_id;
        let workspace_id =
            WorkspaceRegistry::validate_workspace_id(workspace_id).map_err(|e| e.to_string())?;
        let path = PathBuf::from(repo_root);
        if !path.is_absolute() {
            return Err("repo_root must be an absolute path".into());
        }
        let canonical = fs::canonicalize(&path)
            .map_err(|e| format!("Invalid repo_root path '{}': {e}", path.display()))?;
        if !canonical.is_dir() || canonical.parent().is_none() {
            return Err(format!(
                "Repo root '{}' is not a valid project directory",
                canonical.display()
            ));
        }
        // The GUI registers before every spawn: an unchanged registration is answered without
        // queueing behind the global mutation gate or running `git rev-parse`.
        if self.registered_unchanged(workspace_id, &canonical) {
            return Ok(());
        }
        let workspace_gate = self.worktree_gate(gate_key);
        let _workspace_gate = workspace_gate.write();
        let _gate = self.mutation_gate.lock();
        if crate::worktree::is_internal_workspace_id(workspace_id) {
            let _manager = WorktreeManager::try_new(&canonical).map_err(|e| e.to_string())?;
            let mut state = self.catalog_state();
            let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
            candidate.workspaces.insert(
                workspace_id.to_string(),
                CatalogRow {
                    repo_root: canonical,
                    mirror_exposed: false,
                    availability: Availability::Ready,
                    internal: true,
                },
            );
            candidate.revision.0 = candidate
                .revision
                .0
                .checked_add(1)
                .ok_or("Catalog revision exhausted")?;
            if let Err(error) = workspace_catalog::persist(&self.catalog_path, &candidate) {
                *state = Err(format!(
                    "Catalog mutations disabled after persistence failure: {error}"
                ));
                return Err(error);
            }
            *state = Ok(candidate);
            return Ok(());
        }
        let manager = WorktreeManager::try_new(&canonical).map_err(|e| e.to_string())?;
        let mut state = self.catalog_state();
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        if let Some(existing) = candidate.workspaces.get(workspace_id) {
            if existing.repo_root != canonical {
                return Err("Workspace already registered".into());
            }
            if existing.mirror_exposed && self.registry.contains(workspace_id) {
                return Ok(());
            }
        }
        let mut project =
            crate::remote::workspace_api::registration_project(workspace_id, &canonical)?;
        candidate.workspaces.insert(
            workspace_id.to_string(),
            CatalogRow {
                repo_root: canonical,
                mirror_exposed: true,
                availability: Availability::Ready,
                internal: false,
            },
        );
        candidate
            .ownership
            .entry(workspace_id.into())
            .or_default()
            .desktop = true;
        candidate.revision.0 = candidate
            .revision
            .0
            .checked_add(1)
            .ok_or("Catalog revision exhausted")?;
        if let Err(error) = workspace_catalog::persist(&self.catalog_path, &candidate) {
            *state = Err(format!(
                "Catalog mutations disabled after persistence failure: {error}"
            ));
            return Err(error);
        }
        let revision = candidate.revision.0;
        *state = Ok(candidate);
        self.registry.publish(workspace_id.to_string(), manager);
        project.revision = crate::scoped_contracts::Epoch(revision);
        self.machine_events.publish_revision(
            revision,
            "projectRegistered",
            Some(workspace_id),
            None,
            serde_json::json!(project),
        );
        Ok(())
    }

    /// Registry rows the desktop's last list does not name and that carry neither desktop nor
    /// machine ownership. Besides projects it removed, these are a project registered through
    /// the MCP tool, once the desktop next changes its list, and pre-v2 rows it does not list.
    pub fn removed_desktop_projects(&self) -> Result<Vec<String>, String> {
        let catalog = self.catalog()?;
        let Some(listed) = &catalog.desktop_local_projects else {
            return Ok(Vec::new());
        };
        Ok(catalog
            .workspaces
            .iter()
            .filter(|(_, row)| !row.internal)
            .map(|(id, _)| id)
            .filter(|id| !listed.iter().any(|member| &member.workspace_id == *id))
            .filter(|id| {
                catalog
                    .ownership
                    .get(*id)
                    .is_none_or(|owner| !owner.desktop && !owner.machine)
            })
            .cloned()
            .collect())
    }

    pub fn sync_desktop_local_projects(
        &self,
        projects: Vec<workspace_catalog::DesktopLocalProject>,
    ) -> Result<(), String> {
        let _gate = self.mutation_gate.lock();
        let mut candidate = self.catalog()?;
        let mut ids = std::collections::BTreeSet::new();
        let mut members = Vec::with_capacity(projects.len());
        for mut project in projects {
            let validated = WorkspaceRegistry::validate_workspace_id(&project.workspace_id)
                .map_err(|_| "INVALID_REQUEST")?;
            if validated != project.workspace_id || validated == "default" {
                return Err("INVALID_REQUEST".into());
            }
            if !ids.insert(project.workspace_id.clone())
                || !project.repo_root.is_absolute()
                || project.repo_root.parent().is_none()
            {
                return Err("INVALID_REQUEST".into());
            }
            // Membership is the desktop's list; validation only decides which root is
            // recorded. A member that cannot be validated now (offline volume, symlink
            // replacement, an I/O error) stays a member under its last trusted root and is
            // reported unavailable by the inventory probe, so one bad project can never
            // freeze the whole list.
            let validated_root = fs::canonicalize(&project.repo_root).ok().filter(|root| {
                WorktreeManager::try_new(root).is_ok_and(|manager| manager.repo_root() == root)
                    && candidate
                        .workspaces
                        .get(&project.workspace_id)
                        .is_none_or(|row| &row.repo_root == root)
            });
            if let Some(root) = validated_root {
                project.repo_root = root;
            } else if let Some(row) = candidate.workspaces.get(&project.workspace_id) {
                project.repo_root = row.repo_root.clone();
            } else if let Some(previous) = candidate
                .desktop_local_projects
                .iter()
                .flatten()
                .find(|member| member.workspace_id == project.workspace_id)
            {
                project.repo_root = previous.repo_root.clone();
            }
            members.push(project);
        }
        if candidate.desktop_local_projects.as_ref() == Some(&members) {
            return Ok(());
        }
        for owner in candidate.ownership.values_mut() {
            owner.desktop = false;
        }
        for member in &members {
            candidate
                .ownership
                .entry(member.workspace_id.clone())
                .or_default()
                .desktop = true;
        }
        candidate.desktop_local_projects = Some(members);
        candidate.revision.0 = candidate
            .revision
            .0
            .checked_add(1)
            .ok_or("CAPACITY_EXCEEDED")?;
        if let Err(error) = workspace_catalog::persist(&self.catalog_path, &candidate) {
            *self.catalog.lock() = Err("MACHINE_SERVICE_UNAVAILABLE".into());
            return Err(error);
        }
        let revision = candidate.revision.0;
        *self.catalog.lock() = Ok(candidate);
        self.registry.bump_revision();
        self.machine_events.publish_revision(
            revision,
            "inventoryInvalidated",
            None,
            None,
            serde_json::json!({"desktopLocalSnapshotExists": true}),
        );
        Ok(())
    }

    pub fn catalog(&self) -> Result<Catalog, String> {
        self.catalog_state().clone()
    }

    /// Blocking: stores the desktop sidebar model and announces its new revision once.
    pub fn sync_desktop_sidebar(
        &self,
        model: serde_json::Value,
    ) -> Result<u64, super::sidebar_snapshot::SidebarRejection> {
        self.sidebar.store(model, &self.machine_events)
    }

    /// A desktop opened its event stream.
    pub fn desktop_stream_opened(self: &std::sync::Arc<Self>) -> DesktopStreamGuard {
        self.sidebar.desktop_stream_opened(&self.machine_events);
        DesktopStreamGuard(Some(std::sync::Arc::clone(self)))
    }

    /// Open desktop event streams, updated once each open or close has taken effect.
    pub fn desktop_stream_count(&self) -> tokio::sync::watch::Receiver<usize> {
        self.sidebar.desktop_stream_count()
    }

    /// Blocking: every close revokes the current epoch's signals, including non-final closes.
    pub fn desktop_stream_closed(&self) {
        if let Err(error) = self.sidebar.desktop_stream_closed(&self.machine_events) {
            tracing::warn!(%error, "Desktop sidebar invalidation could not be persisted");
        }
    }
}

/// Held for the life of one desktop event stream; dropping it (stream ended, connection closed or
/// the serving task cancelled) runs `desktop_stream_closed` off the async runtime.
pub struct DesktopStreamGuard(Option<std::sync::Arc<DaemonWorkspaceService>>);

impl DesktopStreamGuard {
    /// Finish normal EOF cleanup before the stream handler continues. Drop remains the
    /// cancellation fallback, retaining the service until its blocking cleanup completes.
    pub async fn close(mut self) {
        if let Some(service) = self.0.take() {
            if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
                service.desktop_stream_closed();
                Ok(())
            })
            .await
            {
                tracing::warn!(%error, "Desktop sidebar close task failed");
            }
        }
    }
}

impl Drop for DesktopStreamGuard {
    fn drop(&mut self) {
        let Some(service) = self.0.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(ferryx_foundation::task::boxed_job(move || {
                    service.desktop_stream_closed()
                }));
            }
            Err(_) => service.desktop_stream_closed(),
        }
    }
}

impl DaemonWorkspaceService {
    /// Blocking domain operation; async transports must use run_blocking.
    /// Machine identities adopt a canonical root, unlike compatibility IPC IDs.
    pub fn register_machine(&self, repo_root: &str) -> Result<String, String> {
        let _gate = self.mutation_gate.lock();
        if !PathBuf::from(repo_root).is_absolute() {
            return Err("Absolute root required".into());
        }
        let manager =
            WorktreeManager::try_new(PathBuf::from(repo_root)).map_err(|e| e.to_string())?;
        let mut state = self.catalog_state();
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        if let Some((id, existing)) = candidate
            .workspaces
            .iter()
            .find(|(_, row)| row.repo_root == manager.repo_root())
        {
            let id = id.clone();
            let was_internal = existing.internal;
            let needs_machine = !candidate
                .ownership
                .get(&id)
                .is_some_and(|owner| owner.machine);
            if was_internal || needs_machine {
                if let Some(row) = candidate.workspaces.get_mut(&id) {
                    row.internal = false;
                }
                candidate.ownership.entry(id.clone()).or_default().machine = true;
                let promoted_project = if was_internal {
                    candidate.revision.0 = candidate
                        .revision
                        .0
                        .checked_add(1)
                        .ok_or("Catalog revision exhausted")?;
                    let mut project = crate::remote::workspace_api::registration_project(
                        &id,
                        manager.repo_root(),
                    )?;
                    project.revision = crate::scoped_contracts::Epoch(candidate.revision.0);
                    Some((candidate.revision.0, project))
                } else {
                    None
                };
                if let Err(error) = workspace_catalog::persist(&self.catalog_path, &candidate) {
                    *state = Err("MACHINE_SERVICE_UNAVAILABLE".into());
                    return Err(error);
                }
                *state = Ok(candidate);
                if let Some((revision, project)) = promoted_project {
                    self.machine_events.publish_revision(
                        revision,
                        "projectRegistered",
                        Some(&id),
                        None,
                        serde_json::json!(project),
                    );
                }
            }
            return Ok(id);
        }
        let id = format!("project-{}", uuid::Uuid::new_v4().simple());
        let mut project =
            crate::remote::workspace_api::registration_project(&id, manager.repo_root())?;
        candidate.workspaces.insert(
            id.clone(),
            CatalogRow {
                repo_root: manager.repo_root().to_owned(),
                mirror_exposed: false,
                availability: Availability::Ready,
                internal: false,
            },
        );
        candidate.ownership.entry(id.clone()).or_default().machine = true;
        candidate.revision.0 = candidate
            .revision
            .0
            .checked_add(1)
            .ok_or("Catalog revision exhausted")?;
        if let Err(error) = workspace_catalog::persist(&self.catalog_path, &candidate) {
            *state = Err(format!(
                "Catalog mutations disabled after persistence failure: {error}"
            ));
            return Err(error);
        }
        let revision = candidate.revision.0;
        *state = Ok(candidate);
        project.revision = crate::scoped_contracts::Epoch(revision);
        self.machine_events.publish_revision(
            revision,
            "projectRegistered",
            Some(&id),
            None,
            serde_json::json!(project),
        );
        Ok(id)
    }

    /// Registers a daemon-internal workspace for hub-launched panes (e.g. `<state_dir>/role-panes`
    /// or hub worker worktrees) so they pass the daemon root jail without appearing as projects on
    /// desktop, phone, or remote clients. Reuses an existing user-registered project untouched
    /// unless `hide_existing` is true and the row has no desktop ownership (upgrading an earlier
    /// build's `role-panes` machine row into an internal workspace).
    pub fn register_internal(
        &self,
        repo_root: &str,
        hide_existing: bool,
    ) -> Result<String, String> {
        let _gate = self.mutation_gate.lock();
        if !PathBuf::from(repo_root).is_absolute() {
            return Err("Absolute root required".into());
        }
        let manager =
            WorktreeManager::try_new(PathBuf::from(repo_root)).map_err(|e| e.to_string())?;
        let mut state = self.catalog_state();
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        if let Some((id, existing)) = candidate
            .workspaces
            .iter()
            .find(|(_, row)| row.repo_root == manager.repo_root())
        {
            let id = id.clone();
            let desktop_owned = existing.mirror_exposed
                || candidate
                    .ownership
                    .get(&id)
                    .is_some_and(|owner| owner.desktop);
            if hide_existing && !desktop_owned && !existing.internal {
                if let Some(row) = candidate.workspaces.get_mut(&id) {
                    row.internal = true;
                }
                if let Some(owner) = candidate.ownership.get_mut(&id) {
                    owner.machine = false;
                }
                candidate.revision.0 = candidate
                    .revision
                    .0
                    .checked_add(1)
                    .ok_or("Catalog revision exhausted")?;
                if let Err(error) = workspace_catalog::persist(&self.catalog_path, &candidate) {
                    *state = Err("MACHINE_SERVICE_UNAVAILABLE".into());
                    return Err(error);
                }
                *state = Ok(candidate);
            }
            return Ok(id);
        }
        let id = format!("project-{}", uuid::Uuid::new_v4().simple());
        candidate.workspaces.insert(
            id.clone(),
            CatalogRow {
                repo_root: manager.repo_root().to_owned(),
                mirror_exposed: false,
                availability: Availability::Ready,
                internal: true,
            },
        );
        if let Err(error) = workspace_catalog::persist(&self.catalog_path, &candidate) {
            *state = Err(format!(
                "Catalog mutations disabled after persistence failure: {error}"
            ));
            return Err(error);
        }
        *state = Ok(candidate);
        Ok(id)
    }

    pub fn unregister(&self, workspace_id: &str) -> Result<(), String> {
        let workspace_gate = self.worktree_gate(workspace_id);
        let _workspace_gate = workspace_gate.write();
        let _gate = self.mutation_gate.lock();
        let workspace_id =
            WorkspaceRegistry::validate_workspace_id(workspace_id).map_err(|e| e.to_string())?;
        let mut state = self.catalog_state();
        let mut candidate = state.as_ref().map_err(Clone::clone)?.clone();
        let mut removed = candidate.workspaces.remove(workspace_id).is_some();
        if let Some(projects) = &mut candidate.desktop_local_projects {
            let before = projects.len();
            projects.retain(|project| project.workspace_id != workspace_id);
            removed |= projects.len() != before;
        }
        removed |= candidate.ownership.remove(workspace_id).is_some();
        let removed_observation = candidate.worktree_observations.remove(workspace_id);
        let removed_wt_rev = removed_observation
            .as_deref()
            .and_then(|raw| workspace_catalog::parse_worktree_observation(raw).0);
        removed |= removed_observation.is_some();
        if !removed {
            return Ok(());
        }
        // Preserve the removed workspace's worktree-revision high-water mark so re-registering
        // the same workspace_id later can never regress worktree revisions below prior previews.
        let next_rev = candidate
            .revision
            .0
            .checked_add(1)
            .ok_or("Catalog revision exhausted")?;
        candidate.revision.0 = removed_wt_rev.map_or(next_rev, |rev| next_rev.max(rev.0));
        if let Err(error) = workspace_catalog::persist(&self.catalog_path, &candidate) {
            *state = Err(format!(
                "Catalog mutations disabled after persistence failure: {error}"
            ));
            return Err(error);
        }
        let revision = candidate.revision.0;
        *state = Ok(candidate);
        self.registry.unregister(workspace_id);
        self.machine_events.publish_revision(
            revision,
            "projectRemoved",
            Some(workspace_id),
            None,
            serde_json::json!({}),
        );
        Ok(())
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    /// Verifier (todo 12): right after a deferred boot the remote gateway serves its project
    /// list (`get_workspace_state` -> `WorkspaceSnapshotCache::build`) from the mirror registry.
    /// A mirror-exposed, persisted-Ready catalog workspace must be listed there before the
    /// post-bind scan, as the pre-change boot did.
    #[tokio::test]
    async fn verify12_mirror_workspace_is_listed_before_the_boot_scan() {
        ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let home = fs::canonicalize(root.path()).unwrap();
            let path = home.join("data/machine-workspaces.v1.json");
            let repo = home.join("ws-m");
            fs::create_dir(&repo).unwrap();
            let status = std::process::Command::new("git")
                .args(["init", "--quiet"])
                .arg(&repo)
                .status()
                .unwrap();
            assert!(status.success());
            let mut catalog = Catalog::default();
            catalog.workspaces.insert(
                "ws-m".into(),
                CatalogRow {
                    repo_root: repo.clone(),
                    mirror_exposed: true,
                    availability: Availability::Ready,
                    internal: false,
                },
            );
            workspace_catalog::persist(&path, &catalog).unwrap();
            let registry = WorkspaceRegistry::new();
            let service = DaemonWorkspaceService::load(registry.clone(), path);
            let listed: Vec<String> = registry.list().into_iter().map(|(id, _)| id).collect();
            assert_eq!(
                listed,
                vec!["ws-m".to_string()],
                "remote project list during the boot window"
            );
            let manager = registry.manager("ws-m").unwrap();
            assert_eq!(manager.repo_root(), repo);
            assert!(
                manager.is_git_backed(),
                "the unprobed manager probes Git on first use"
            );
            service.resolve_boot_availability();
            assert!(
                registry.contains("ws-m"),
                "the scan keeps a root that still resolves"
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    /// The daemon boot loads 30 catalog workspaces without probing a root: no `git` runs and only
    /// the mirror rows last persisted Ready reach the mirror registry before the listener binds.
    /// The scan afterwards resolves every row and publishes the mirror rows; a removal that raced
    /// the scan wins, and a root that vanished while the daemon was down resolves to Missing and
    /// is withdrawn from the mirror registry.
    #[tokio::test]
    async fn boot_load_defers_the_workspace_scan_until_resolved() {
        ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let home = fs::canonicalize(root.path()).unwrap();
            let path = home.join("data/machine-workspaces.v1.json");
            let mut catalog = Catalog::default();
            for index in 0..30 {
                let repo = home.join(format!("ws-{index}"));
                fs::create_dir(&repo).unwrap();
                if index % 3 == 0 {
                    let status = std::process::Command::new("git")
                        .args(["init", "--quiet"])
                        .arg(&repo)
                        .status()
                        .unwrap();
                    assert!(status.success());
                }
                // Persisted availability is stale on purpose: only the scan may change it.
                catalog.workspaces.insert(
                    format!("ws-{index}"),
                    CatalogRow {
                        repo_root: repo,
                        mirror_exposed: index % 2 == 0,
                        availability: Availability::Invalid,
                        internal: false,
                    },
                );
            }
            catalog.workspaces.insert(
                "gone".into(),
                CatalogRow {
                    repo_root: home.join("gone"),
                    mirror_exposed: true,
                    availability: Availability::Ready,
                    internal: false,
                },
            );
            workspace_catalog::persist(&path, &catalog).unwrap();

            let registry = WorkspaceRegistry::new();
            let started = std::time::Instant::now();
            let service = DaemonWorkspaceService::load(registry.clone(), path.clone());
            let elapsed = started.elapsed();
            assert!(
                elapsed <= std::time::Duration::from_millis(50),
                "loading 31 catalog workspaces took {elapsed:?}"
            );
            assert!(service.boot_scan_pending());
            let listed: Vec<String> = registry.list().into_iter().map(|(id, _)| id).collect();
            assert_eq!(
                listed,
                vec!["gone".to_string()],
                "only persisted-Ready mirror rows are listed"
            );
            let loaded = service.catalog().unwrap();
            assert_eq!(
                loaded.workspaces["ws-0"].availability,
                Availability::Invalid
            );
            assert_eq!(loaded.workspaces["gone"].availability, Availability::Ready);

            service.unregister("ws-2").unwrap();
            service.resolve_boot_availability();

            assert!(!service.boot_scan_pending());
            let resolved = service.catalog().unwrap();
            for index in (0..30).filter(|index| *index != 2) {
                let id = format!("ws-{index}");
                assert_eq!(
                    resolved.workspaces[&id].availability,
                    Availability::Ready,
                    "{id}"
                );
                assert_eq!(
                    registry.contains(&id),
                    index % 2 == 0,
                    "{id} mirror publication"
                );
            }
            assert!(!resolved.workspaces.contains_key("ws-2"));
            assert!(!registry.contains("ws-2"), "a removal during the scan wins");
            assert_eq!(
                resolved.workspaces["gone"].availability,
                Availability::Missing
            );
            assert!(!registry.contains("gone"));
            let revision = registry.revision();
            service.resolve_boot_availability();
            assert_eq!(registry.revision(), revision, "the scan runs once");
            drop(service);
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unregister_removes_desktop_membership_and_revokes_worktree_access() {
        ferryx_foundation::blocking::run_blocking(|| {
            for registered in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let project = root.path().join("project");
                fs::create_dir(&project).unwrap();
                let path = root.path().join("data/catalog");
                let registry = WorkspaceRegistry::new();
                let service = DaemonWorkspaceService::new(registry.clone(), path.clone());
                if registered {
                    service.register("ws", project.to_str().unwrap()).unwrap();
                }
                service
                    .sync_desktop_local_projects(vec![workspace_catalog::DesktopLocalProject {
                        workspace_id: "ws".into(),
                        repo_root: project,
                    }])
                    .unwrap();
                service
                    .observe_worktrees(
                        "ws",
                        "digest".into(),
                        std::time::Instant::now() + std::time::Duration::from_secs(5),
                    )
                    .unwrap();
                let manager = service.worktree_manager("ws", false).unwrap();
                // Also verify registry cleanup for a desktop-only catalog member.
                registry.publish("ws".into(), manager);
                let revision = service.catalog().unwrap().revision.0;
                let mut events = service.machine_events.subscribe();

                service.unregister("ws").unwrap();

                assert_eq!(
                    service.worktree_manager("ws", false).err().as_deref(),
                    Some("PROJECT_NOT_FOUND")
                );
                assert!(!registry.contains("ws"));
                let disk = workspace_catalog::load(&path).unwrap();
                assert_eq!(disk.revision.0, revision + 1);
                assert!(!disk.workspaces.contains_key("ws"));
                assert_eq!(disk.desktop_local_projects, Some(vec![]));
                assert!(!disk.ownership.contains_key("ws"));
                assert!(!disk.worktree_observations.contains_key("ws"));
                let event = events.try_recv().unwrap();
                assert_eq!(event["type"], "projectRemoved");
                assert_eq!(event["workspaceId"], "ws");
                service.unregister("ws").unwrap();
                assert_eq!(service.catalog().unwrap().revision.0, revision + 1);
                assert!(matches!(
                    events.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ));
                let restarted = DaemonWorkspaceService::new(WorkspaceRegistry::new(), path);
                assert_eq!(
                    restarted.worktree_manager("ws", false).err().as_deref(),
                    Some("PROJECT_NOT_FOUND")
                );
                drop(restarted);
                drop(service);
                root.close().unwrap();
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unregister_persists_observation_only_and_ownership_only_removals() {
        ferryx_foundation::blocking::run_blocking(|| {
            for observation_only in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let path = root.path().join("data/catalog");
                let mut catalog = Catalog::default();
                if observation_only {
                    catalog
                        .worktree_observations
                        .insert("ws".into(), "digest".into());
                } else {
                    catalog
                        .ownership
                        .insert("ws".into(), workspace_catalog::Ownership::default());
                }
                workspace_catalog::persist(&path, &catalog).unwrap();
                let service = DaemonWorkspaceService::new(WorkspaceRegistry::new(), path.clone());
                let mut events = service.machine_events.subscribe();
                service.unregister("ws").unwrap();
                let disk = workspace_catalog::load(&path).unwrap();
                assert_eq!(disk.revision.0, 1);
                assert!(disk.worktree_observations.is_empty());
                assert!(disk.ownership.is_empty());
                assert_eq!(events.try_recv().unwrap()["type"], "projectRemoved");
                service.unregister("ws").unwrap();
                assert_eq!(service.catalog().unwrap().revision.0, 1);
                assert!(matches!(
                    events.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ));
                drop(service);
                root.close().unwrap();
            }
            Ok(())
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn r28_rust_one_unvalidatable_member_does_not_freeze_desktop_membership() {
        ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let home = fs::canonicalize(root.path()).unwrap();
            let scratch = home.join("scratch");
            let added = home.join("added");
            fs::create_dir(&scratch).unwrap();
            fs::create_dir(&added).unwrap();
            let service =
                DaemonWorkspaceService::new(WorkspaceRegistry::new(), home.join("data/catalog"));
            let member =
                |id: &str, path: &std::path::Path| workspace_catalog::DesktopLocalProject {
                    workspace_id: id.into(),
                    repo_root: path.to_path_buf(),
                };
            service
                .sync_desktop_local_projects(vec![member("scratch", &scratch)])
                .unwrap();
            // A Git repository appears above the plain folder, so it no longer validates.
            let status = std::process::Command::new("git")
                .arg("init")
                .arg("-q")
                .arg(&home)
                .status()
                .unwrap();
            assert!(status.success());
            service
                .sync_desktop_local_projects(vec![
                    member("scratch", &scratch),
                    member("added", &added),
                ])
                .unwrap();
            let members = service.catalog().unwrap().desktop_local_projects.unwrap();
            assert_eq!(
                members
                    .iter()
                    .map(|m| m.workspace_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["scratch", "added"]
            );
            assert_eq!(members[0].repo_root, scratch);
            drop(service);
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn desktop_snapshot_is_idempotent_retains_rows_and_persists_empty() {
        ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let plain = root.path().join("plain");
            fs::create_dir(&plain).unwrap();
            let path = root.path().join("data/catalog");
            let service = DaemonWorkspaceService::new(WorkspaceRegistry::new(), path.clone());
            service.register("legacy", plain.to_str().unwrap()).unwrap();
            let members = vec![workspace_catalog::DesktopLocalProject {
                workspace_id: "offline".into(),
                repo_root: root.path().join("absent/repo"),
            }];
            service
                .sync_desktop_local_projects(members.clone())
                .unwrap();
            let revision = service.catalog().unwrap().revision;
            service.sync_desktop_local_projects(members).unwrap();
            assert_eq!(service.catalog().unwrap().revision, revision);
            service.sync_desktop_local_projects(vec![]).unwrap();
            drop(service);
            let restarted = DaemonWorkspaceService::new(WorkspaceRegistry::new(), path);
            let catalog = restarted.catalog().unwrap();
            assert_eq!(catalog.desktop_local_projects, Some(vec![]));
            assert!(catalog.workspaces.contains_key("legacy"));
            assert!(plain.is_dir());
            drop(restarted);
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn desktop_snapshot_rejects_remote_duplicate_and_placeholder_without_mutation() {
        ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let service = DaemonWorkspaceService::new(
                WorkspaceRegistry::new(),
                root.path().join("data/catalog"),
            );
            for id in ["ssh:remote", "daemon:remote", "default"] {
                assert!(service
                    .sync_desktop_local_projects(vec![workspace_catalog::DesktopLocalProject {
                        workspace_id: id.into(),
                        repo_root: root.path().join("missing"),
                    }])
                    .is_err());
            }
            let member = workspace_catalog::DesktopLocalProject {
                workspace_id: "a".into(),
                repo_root: root.path().join("missing"),
            };
            assert!(service
                .sync_desktop_local_projects(vec![member.clone(), member])
                .is_err());
            assert!(service.catalog().unwrap().desktop_local_projects.is_none());
            assert_eq!(service.catalog().unwrap().revision.0, 0);
            drop(service);
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unrelated_workspace_registration_progresses_while_workspace_fenced() {
        let (root, service) = ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let service = std::sync::Arc::new(DaemonWorkspaceService::new(
                WorkspaceRegistry::new(),
                root.path().join("data/catalog"),
            ));
            fs::create_dir(root.path().join("other")).unwrap();
            Ok((root, service))
        })
        .await
        .unwrap();
        let other = root.path().join("other");
        let worker_service = service.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            let fence = worker_service.worktree_gate("busy");
            let held = fence.write();
            assert!(worker_service.worktree_gate("busy").try_write().is_none());
            let (completed, progress) = std::sync::mpsc::sync_channel(1);
            let registering_service = worker_service.clone();
            let worker = std::thread::spawn(move || {
                let result = registering_service.register("other", other.to_str().unwrap());
                completed.send(result).unwrap();
            });
            let progress = progress.recv_timeout(std::time::Duration::from_secs(5));
            drop(held);
            worker.join().unwrap();
            progress.unwrap().unwrap();
            assert!(worker_service.registry.contains("other"));
            Ok(())
        })
        .await
        .unwrap();
        drop(service);
        ferryx_foundation::blocking::run_blocking(move || {
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }
    /// Re-registering an unchanged workspace is answered without the workspace or mutation
    /// gate and changes nothing: same catalog revision, no event, still published.
    #[test]
    fn reregistering_an_unchanged_workspace_is_a_gate_free_no_op() {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap();
        let repo = home.join("repo");
        fs::create_dir(&repo).unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(&repo)
            .status()
            .unwrap();
        assert!(status.success());
        let path = home.join("data/machine-workspaces.v1.json");
        let registry = WorkspaceRegistry::new();
        let service =
            std::sync::Arc::new(DaemonWorkspaceService::new(registry.clone(), path.clone()));
        service.register("ws", repo.to_str().unwrap()).unwrap();
        let revision = service.catalog().unwrap().revision;
        let registry_revision = registry.revision();
        let mut events = service.machine_events.subscribe();

        let workspace_gate = service.worktree_gate("ws");
        let held_workspace = workspace_gate.write();
        let held_mutation = service.mutation_gate.lock();
        let (completed, result) = std::sync::mpsc::sync_channel(1);
        let worker_service = service.clone();
        let worker_repo = repo.clone();
        let worker = std::thread::spawn(move || {
            completed
                .send(worker_service.register("ws", worker_repo.to_str().unwrap()))
                .unwrap();
        });
        let result = result.recv_timeout(std::time::Duration::from_secs(5));
        drop(held_mutation);
        drop(held_workspace);
        worker.join().unwrap();
        result
            .expect("an unchanged registration must not wait on the gates")
            .unwrap();

        assert_eq!(service.catalog().unwrap().revision, revision);
        assert_eq!(workspace_catalog::load(&path).unwrap().revision, revision);
        assert_eq!(registry.revision(), registry_revision);
        assert_eq!(registry.manager("ws").unwrap().repo_root(), repo);
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        drop(service);
        root.close().unwrap();
    }
    #[test]
    fn post_rename_sync_failure_fences_publication() {
        let root = tempfile::tempdir().unwrap();
        let plain = root.path().join("plain");
        fs::create_dir(&plain).unwrap();
        let path = root.path().join("data/machine-workspaces.v1.json");
        let registry = WorkspaceRegistry::new();
        let service = DaemonWorkspaceService::new(registry.clone(), path.clone());
        service
            .register("existing", plain.to_str().unwrap())
            .unwrap();
        let revision = registry.revision();
        workspace_catalog::FAIL_DIRECTORY_SYNC.with(|fail| fail.set(true));
        let error = service
            .register("ambiguous", plain.to_str().unwrap())
            .unwrap_err();
        assert!(error.contains("post-rename"));
        assert!(!registry.contains("ambiguous"));
        assert_eq!(registry.revision(), revision);
        let disk = workspace_catalog::load(&path).unwrap();
        assert!(disk.workspaces.contains_key("ambiguous"));
        // The fence lasts only until the committed file is read back: the catalog then holds what
        // a daemon restart would load, and the next mutation commits without a restart.
        let recovered = service
            .catalog()
            .expect("the catalog reloads from its file");
        assert!(recovered.workspaces.contains_key("ambiguous"));
        service
            .register("after", plain.to_str().unwrap())
            .expect("a write after the failure commits");
        assert!(registry.contains("after"));
        let disk = workspace_catalog::load(&path).unwrap();
        assert!(disk.workspaces.contains_key("after"));
        eprintln!("SYNC_FAILURE after rename: no success/publication, catalog reloaded from disk");
        let receipt = root.path().to_owned();
        root.close().unwrap();
        eprintln!(
            "SYNC_FAILURE CLEANUP root={} absent={}",
            receipt.display(),
            !receipt.exists()
        );
    }

    #[test]
    fn observe_worktrees_isolates_per_workspace_revisions_from_catalog_revision() {
        let root = tempfile::tempdir().unwrap();
        let ws_a = root.path().join("ws-a");
        let ws_b = root.path().join("ws-b");
        fs::create_dir(&ws_a).unwrap();
        fs::create_dir(&ws_b).unwrap();
        let path = root.path().join("data/machine-workspaces.v1.json");
        let service = DaemonWorkspaceService::new(WorkspaceRegistry::new(), path.clone());
        service.register("ws-a", ws_a.to_str().unwrap()).unwrap();
        service.register("ws-b", ws_b.to_str().unwrap()).unwrap();
        let catalog_rev_before = service.catalog().unwrap().revision;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

        let rev_a1 = service
            .observe_worktrees("ws-a", "digest-a1".into(), deadline)
            .unwrap();
        assert!(rev_a1.0 > catalog_rev_before.0);
        assert_eq!(service.catalog().unwrap().revision, catalog_rev_before);

        let rev_a1_again = service
            .observe_worktrees("ws-a", "digest-a1".into(), deadline)
            .unwrap();
        assert_eq!(rev_a1_again, rev_a1);

        let rev_b1 = service
            .observe_worktrees("ws-b", "digest-b1".into(), deadline)
            .unwrap();
        let rev_b2 = service
            .observe_worktrees("ws-b", "digest-b2".into(), deadline)
            .unwrap();
        assert!(rev_b2.0 > rev_b1.0);
        assert_eq!(service.catalog().unwrap().revision, catalog_rev_before);
        assert_eq!(
            service
                .observe_worktrees("ws-a", "digest-a1".into(), deadline)
                .unwrap(),
            rev_a1
        );

        drop(service);
        let restarted = DaemonWorkspaceService::new(WorkspaceRegistry::new(), path);
        assert_eq!(restarted.catalog().unwrap().revision, catalog_rev_before);
        assert_eq!(
            restarted
                .observe_worktrees("ws-a", "digest-a1".into(), deadline)
                .unwrap(),
            rev_a1
        );
        assert_eq!(
            restarted
                .observe_worktrees("ws-b", "digest-b2".into(), deadline)
                .unwrap(),
            rev_b2
        );
        drop(restarted);
        root.close().unwrap();
    }

    #[test]
    fn observe_worktrees_pins_legacy_bare_digest_without_bumping_catalog_revision() {
        let root = tempfile::tempdir().unwrap();
        let ws_a = root.path().join("ws-a");
        let ws_b = root.path().join("ws-b");
        fs::create_dir(&ws_a).unwrap();
        fs::create_dir(&ws_b).unwrap();
        let ws_a_canon = fs::canonicalize(&ws_a).unwrap();
        let path = root.path().join("data/machine-workspaces.v1.json");
        let mut legacy = Catalog::default();
        legacy.revision = crate::scoped_contracts::Epoch(7);
        legacy.workspaces.insert(
            "ws-a".into(),
            CatalogRow {
                repo_root: ws_a_canon,
                mirror_exposed: true,
                availability: Availability::Ready,
                internal: false,
            },
        );
        legacy
            .worktree_observations
            .insert("ws-a".into(), "legacyhex".into());
        workspace_catalog::persist(&path, &legacy).unwrap();

        let service = DaemonWorkspaceService::new(WorkspaceRegistry::new(), path.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

        service.register("ws-b", ws_b.to_str().unwrap()).unwrap();
        assert_eq!(
            service.catalog().unwrap().revision,
            crate::scoped_contracts::Epoch(8)
        );
        let pinned = service
            .observe_worktrees("ws-a", "legacyhex".into(), deadline)
            .unwrap();
        assert_eq!(pinned, crate::scoped_contracts::Epoch(7));
        assert_eq!(
            service.catalog().unwrap().revision,
            crate::scoped_contracts::Epoch(8)
        );
        drop(service);
        root.close().unwrap();
    }

    #[test]
    fn unregister_preserves_worktree_revision_high_water_mark_across_reregister() {
        let root = tempfile::tempdir().unwrap();
        let ws_a = root.path().join("ws-a");
        fs::create_dir(&ws_a).unwrap();
        let path = root.path().join("data/machine-workspaces.v1.json");
        let service = DaemonWorkspaceService::new(WorkspaceRegistry::new(), path);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

        service.register("ws-a", ws_a.to_str().unwrap()).unwrap();
        let rev_1 = service
            .observe_worktrees("ws-a", "d1".into(), deadline)
            .unwrap();
        let rev_2 = service
            .observe_worktrees("ws-a", "d2".into(), deadline)
            .unwrap();
        let rev_3 = service
            .observe_worktrees("ws-a", "d3".into(), deadline)
            .unwrap();
        assert!(rev_3.0 > rev_2.0 && rev_2.0 > rev_1.0);

        service.unregister("ws-a").unwrap();
        assert!(service.catalog().unwrap().revision.0 >= rev_3.0);

        service.register("ws-a", ws_a.to_str().unwrap()).unwrap();
        let rev_after = service
            .observe_worktrees("ws-a", "d4".into(), deadline)
            .unwrap();
        assert!(
            rev_after.0 > rev_3.0,
            "re-registered workspace revision {rev_after:?} must stay strictly above prior {rev_3:?}"
        );
        drop(service);
        root.close().unwrap();
    }

    #[test]
    fn register_internal_keeps_supervisor_folders_out_of_user_project_listings() {
        let root = tempfile::tempdir().unwrap();
        let role_panes = root.path().join("role-panes");
        let user_repo = root.path().join("user-repo");
        fs::create_dir(&role_panes).unwrap();
        fs::create_dir(&user_repo).unwrap();
        let path = root.path().join("data/machine-workspaces.v1.json");
        let service = DaemonWorkspaceService::new(WorkspaceRegistry::new(), path);
        let mut events = service.machine_events.subscribe();

        // A brand-new hub internal workspace is stored for root-jail resolution, emits no
        // `projectRegistered` event, and never appears in `catalog.projects()`.
        let internal_id = service
            .register_internal(role_panes.to_str().unwrap(), true)
            .unwrap();
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(service
            .catalog()
            .unwrap()
            .projects()
            .iter()
            .all(|p| p.workspace_id != internal_id));
        assert!(service.worktree_manager(&internal_id, false).is_ok());

        // An existing user desktop project is reused untouched even with `hide_existing = true`.
        service
            .register("user-ws", user_repo.to_str().unwrap())
            .unwrap();
        let reused = service
            .register_internal(user_repo.to_str().unwrap(), true)
            .unwrap();
        assert_eq!(reused, "user-ws");
        assert!(!service.catalog().unwrap().workspaces["user-ws"].internal);

        // An older build's machine-owned `role-panes` row is upgraded to `internal = true`.
        let legacy = root.path().join("legacy-role-panes");
        fs::create_dir(&legacy).unwrap();
        let legacy_id = service.register_machine(legacy.to_str().unwrap()).unwrap();
        assert!(service
            .catalog()
            .unwrap()
            .projects()
            .iter()
            .any(|p| p.workspace_id == legacy_id));
        let upgraded = service
            .register_internal(legacy.to_str().unwrap(), true)
            .unwrap();
        assert_eq!(upgraded, legacy_id);
        assert!(service.catalog().unwrap().workspaces[&legacy_id].internal);
        assert!(service
            .catalog()
            .unwrap()
            .projects()
            .iter()
            .all(|p| p.workspace_id != legacy_id));

        // Explicitly registering that path via `register_machine` promotes it back to visible.
        let promoted = service.register_machine(legacy.to_str().unwrap()).unwrap();
        assert_eq!(promoted, legacy_id);
        assert!(!service.catalog().unwrap().workspaces[&legacy_id].internal);
        assert!(service
            .catalog()
            .unwrap()
            .projects()
            .iter()
            .any(|p| p.workspace_id == legacy_id));
        root.close().unwrap();
    }

    #[test]
    fn nested_plain_folder_inside_enclosing_git_repo_stays_ready_and_opens_worktree_manager() {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap();
        let parent_repo = home.join("project");
        let nested_plain = parent_repo.join("lectures");
        fs::create_dir_all(&nested_plain).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(&parent_repo)
            .status()
            .unwrap()
            .success());

        // Simulate an existing catalog row that an earlier build persisted as `Invalid`.
        let catalog_path = home.join("data/machine-workspaces.v1.json");
        let mut catalog = Catalog::default();
        catalog.workspaces.insert(
            "lectures".into(),
            CatalogRow {
                repo_root: nested_plain.clone(),
                mirror_exposed: true,
                availability: Availability::Invalid,
                internal: false,
            },
        );
        workspace_catalog::persist(&catalog_path, &catalog).unwrap();

        let registry = WorkspaceRegistry::new();
        let service = DaemonWorkspaceService::new(registry.clone(), catalog_path);
        assert_eq!(
            service.catalog().unwrap().workspaces["lectures"].availability,
            Availability::Ready
        );
        assert!(registry.contains("lectures"));

        // Re-registering and resolving the worktree manager both succeed without walking up.
        assert!(service.registered_unchanged("lectures", &nested_plain));
        service
            .register("lectures", nested_plain.to_str().unwrap())
            .unwrap();
        let manager = service.worktree_manager("lectures", false).unwrap();
        assert_eq!(manager.repo_root(), nested_plain);
        assert!(!manager.is_git_backed());

        // A freshly registered sibling plain folder under the same parent repo also succeeds.
        let sibling = parent_repo.join("notes");
        fs::create_dir_all(&sibling).unwrap();
        service
            .register("notes", sibling.to_str().unwrap())
            .unwrap();
        let sibling_mgr = service.worktree_manager("notes", false).unwrap();
        assert_eq!(sibling_mgr.repo_root(), sibling);
        assert!(!sibling_mgr.is_git_backed());

        root.close().unwrap();
    }
}
