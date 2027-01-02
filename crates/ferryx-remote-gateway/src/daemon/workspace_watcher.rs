//! Subscription-owned native watches: one bounded wakeup, no idle Git scans.
use super::DaemonWorkspaceService;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

const WATCH_DEBOUNCE: Duration = Duration::from_millis(100);
/// Minimum interval between consecutive filesystem-driven inventory invalidations so sustained
/// writes inside a watched tree cannot spin full inventory rebuilds at 10 Hz.
const MIN_FILESYSTEM_INVALIDATION_SPACING: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum GitAdminDepth {
    None,
    GitDir,
    WorktreesDir,
    WorktreeEntry,
}

fn is_transient_git_entry(name: &str) -> bool {
    matches!(
        name,
        "objects"
            | "logs"
            | "index"
            | "index.lock"
            | "FETCH_HEAD"
            | "COMMIT_EDITMSG"
            | "ORIG_HEAD"
            | "MERGE_MSG"
    )
}

/// Build output, dependency trees and Git index/object/log churn never change project inventory.
/// Only the part below the deepest watched root is inspected, so a root whose own path contains
/// such a name keeps reporting.
fn is_noise_path(roots: &[PathBuf], path: &std::path::Path) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if matches!(
            name,
            "index" | "index.lock" | "FETCH_HEAD" | "ORIG_HEAD" | "COMMIT_EDITMSG" | "MERGE_MSG"
        ) && path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|parent| parent == ".git" || parent.ends_with(".git"))
        {
            return true;
        }
    }
    let Some(relative) = roots
        .iter()
        .filter_map(|root| path.strip_prefix(root).ok())
        .min_by_key(|relative| relative.components().count())
    else {
        return false;
    };
    let mut git_depth = GitAdminDepth::None;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            git_depth = GitAdminDepth::None;
            continue;
        };
        let Some(name_str) = name.to_str() else {
            git_depth = GitAdminDepth::None;
            continue;
        };
        if matches!(
            name_str,
            "target"
                | "node_modules"
                | ".next"
                | "dist"
                | "build"
                | ".build"
                | ".turbo"
                | ".cache"
                | ".venv"
                | "__pycache__"
                | ".ferryx-worktrees"
                | ".orca-worktrees"
                | ".omo"
                | ".openpeach-cache"
                | ".gradle"
                | ".swiftpm"
                | ".dart_tool"
                | "DerivedData"
                | ".DS_Store"
        ) {
            return true;
        }
        match git_depth {
            GitAdminDepth::GitDir if is_transient_git_entry(name_str) => return true,
            GitAdminDepth::GitDir if name_str == "worktrees" => {
                git_depth = GitAdminDepth::WorktreesDir;
            }
            GitAdminDepth::WorktreesDir => {
                git_depth = GitAdminDepth::WorktreeEntry;
            }
            GitAdminDepth::WorktreeEntry if is_transient_git_entry(name_str) => return true,
            _ => {
                git_depth = if name_str == ".git" {
                    GitAdminDepth::GitDir
                } else {
                    GitAdminDepth::None
                };
            }
        }
    }
    false
}

/// Resolves `(git_dir, common_dir)` for a repository root without spawning a `git` subprocess.
fn resolve_git_watch_dirs(repo_root: &std::path::Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = repo_root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let raw = std::fs::read_to_string(&dot_git).ok()?;
        let target = raw.lines().next()?.trim().strip_prefix("gitdir:")?.trim();
        if target.is_empty() {
            return None;
        }
        let path = PathBuf::from(target);
        let resolved = if path.is_absolute() {
            path
        } else {
            repo_root.join(path)
        };
        std::fs::canonicalize(&resolved).unwrap_or(resolved)
    } else {
        return None;
    };
    if !git_dir.is_dir() {
        return None;
    }
    let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .and_then(|raw| {
            raw.lines()
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .map(|rel| {
            let p = PathBuf::from(rel);
            let resolved = if p.is_absolute() { p } else { git_dir.join(p) };
            std::fs::canonicalize(&resolved).unwrap_or(resolved)
        })
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| git_dir.clone());
    Some((git_dir, common_dir))
}

pub struct WorkspaceWatch {
    watcher: RecommendedWatcher,
    paths: BTreeMap<PathBuf, bool>,
    // Recursive roots read by the native callback to classify noise paths.
    noise_roots: Arc<parking_lot::RwLock<Vec<PathBuf>>>,
    changed: tokio::sync::mpsc::Receiver<()>,
    debounce: Option<tokio::time::Instant>,
    last_wakeup: Option<tokio::time::Instant>,
    // The worker, not its cancellable caller, owns refresh admission.
    refresh_slot: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl WorkspaceWatch {
    pub fn new() -> Result<Self, String> {
        let (sender, changed) = tokio::sync::mpsc::channel(1);
        let noise_roots = Arc::new(parking_lot::RwLock::new(Vec::<PathBuf>::new()));
        let roots = noise_roots.clone();
        let watcher =
            notify::recommended_watcher(move |event: Result<notify::Event, notify::Error>| {
                match event {
                    Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => return,
                    Ok(event)
                        if !event.paths.is_empty() && {
                            let roots = roots.read();
                            event.paths.iter().all(|path| is_noise_path(&roots, path))
                        } =>
                    {
                        return
                    }
                    Err(error) => tracing::warn!(%error, "Workspace watch failed"),
                    _ => {}
                }
                // Full means an invalidation is already pending; closed means unsubscribe.
                let _ = sender.try_send(());
            })
            .map_err(|error| {
                tracing::warn!(%error, "Workspace watcher could not start");
                "MACHINE_SERVICE_UNAVAILABLE"
            })?;
        Ok(Self {
            watcher,
            paths: BTreeMap::new(),
            noise_roots,
            changed,
            debounce: None,
            last_wakeup: None,
            refresh_slot: None,
        })
    }
    pub async fn refresh_bounded(
        mut self,
        service: Arc<DaemonWorkspaceService>,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<Self, String> {
        self.refresh_slot = Some(slot);
        let mut watcher = self.refresh(service).await?;
        watcher.refresh_slot = None;
        Ok(watcher)
    }
    pub async fn refresh(mut self, service: Arc<DaemonWorkspaceService>) -> Result<Self, String> {
        ferryx_foundation::blocking::run_blocking(move || {
            #[cfg(any(test, feature = "test-support"))]
            if let Some(probe) = service.transaction_probe.read().clone() {
                probe("watchRefreshRequested");
            }
            let catalog = service
                .catalog()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            let mut paths = BTreeMap::new();
            for (workspace_id, row) in &catalog.workspaces {
                if crate::worktree::is_internal_workspace_id(workspace_id) {
                    continue;
                }
                // A registration can outlive its directories (temp or removed worktrees).
                // The native backend refuses to watch a missing path, and one refusal fails
                // the whole inventory snapshot, so only existing directories are watched.
                //
                // Watch metadata paths only — never the full working tree recursively — so
                // ordinary source edits never trigger full-catalog `inventoryInvalidated` storms:
                // - parent dir (NonRecursive): detects repo rename/delete/recreate
                // - repo root (NonRecursive): detects `.git` creation/removal
                // - git_dir & common_dir (NonRecursive): detects HEAD/config/packed-refs changes
                // - common_dir/refs/heads (Recursive): detects branch commits & checkouts
                if let Some(parent) = row.repo_root.parent().filter(|parent| parent.is_dir()) {
                    paths.entry(parent.to_owned()).or_insert(false);
                }
                if row.repo_root.is_dir() {
                    paths.entry(row.repo_root.clone()).or_insert(false);
                    if let Some((git_dir, common_dir)) = resolve_git_watch_dirs(&row.repo_root) {
                        paths.entry(git_dir).or_insert(false);
                        paths.entry(common_dir.clone()).or_insert(false);
                        let refs_heads = common_dir.join("refs").join("heads");
                        if refs_heads.is_dir() {
                            paths.insert(refs_heads, true);
                        }
                        let worktrees_admin = common_dir.join("worktrees");
                        if worktrees_admin.is_dir() {
                            paths.insert(worktrees_admin, true);
                        }
                    }
                }
            }
            if paths.len() > 2048 {
                return Err(ferryx_foundation::ipc_error::IpcError::internal(
                    "CAPACITY_EXCEEDED",
                ));
            }
            for (path, recursive) in &self.paths {
                if paths.get(path) != Some(recursive) {
                    match self.watcher.unwatch(path) {
                        Ok(()) => {}
                        // The backend already dropped the watch of a directory that was
                        // moved or removed, which is what this refresh is reacting to.
                        Err(error) if matches!(error.kind, notify::ErrorKind::WatchNotFound) => {}
                        Err(error) => {
                            tracing::warn!(%error, ?path, "Workspace unwatch failed");
                            return Err(ferryx_foundation::ipc_error::IpcError::internal(
                                "MACHINE_SERVICE_UNAVAILABLE",
                            ));
                        }
                    }
                }
            }
            for (path, recursive) in &paths {
                if self.paths.get(path) != Some(recursive) {
                    self.watcher
                        .watch(
                            path,
                            if *recursive {
                                RecursiveMode::Recursive
                            } else {
                                RecursiveMode::NonRecursive
                            },
                        )
                        .map_err(|error| {
                            tracing::warn!(%error, ?path, "Workspace watch failed");
                            ferryx_foundation::ipc_error::IpcError::internal(
                                "MACHINE_SERVICE_UNAVAILABLE",
                            )
                        })?;
                }
            }
            *self.noise_roots.write() = catalog
                .workspaces
                .values()
                .filter(|row| row.repo_root.is_dir())
                .map(|row| row.repo_root.clone())
                .collect();
            self.paths = paths;
            Ok(self)
        })
        .await
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".into())
    }
    pub async fn changed(&mut self) {
        if self.debounce.is_none() {
            if self.changed.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
            let now = tokio::time::Instant::now();
            let mut due = now + WATCH_DEBOUNCE;
            if let Some(last) = self.last_wakeup {
                let earliest = last + MIN_FILESYSTEM_INVALIDATION_SPACING;
                if earliest > due {
                    due = earliest;
                }
            }
            self.debounce = Some(due);
        }
        // Retain the deadline across select cancellation by another event.
        tokio::time::sleep_until(self.debounce.expect("pending invalidation")).await;
        while self.changed.try_recv().is_ok() {}
        self.debounce = None;
        self.last_wakeup = Some(tokio::time::Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{machine_protocol::Availability, workspace_catalog::CatalogRow};

    #[tokio::test]
    async fn parent_watch_promoted_to_project_observes_git_metadata_and_ignores_working_tree() {
        // Given a parent watched nonrecursively for one registered child.
        let (root, service, parent, head_file, source_file) =
            ferryx_foundation::blocking::run_blocking(|| {
                let root = tempfile::tempdir().unwrap();
                let parent = root.path().join("parent");
                std::fs::create_dir_all(parent.join("child")).unwrap();
                std::fs::create_dir_all(parent.join(".git/refs/heads")).unwrap();
                std::fs::create_dir_all(parent.join("src/deep")).unwrap();
                let parent = std::fs::canonicalize(parent).unwrap();
                let head_file = parent.join(".git/HEAD");
                let source_file = parent.join("src/deep/main.rs");
                std::fs::write(&head_file, b"ref: refs/heads/main\n").unwrap();
                std::fs::write(&source_file, b"fn main() {}\n").unwrap();
                let service = Arc::new(DaemonWorkspaceService::new(
                    crate::worktree::WorkspaceRegistry::new(),
                    root.path().join("data/catalog"),
                ));
                service.catalog.lock().as_mut().unwrap().workspaces.insert(
                    "child".into(),
                    CatalogRow {
                        repo_root: parent.join("child"),
                        mirror_exposed: false,
                        availability: Availability::Ready,
                        internal: false,
                    },
                );
                Ok((root, service, parent, head_file, source_file))
            })
            .await
            .unwrap();
        let (observed, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut watcher = WorkspaceWatch::new().unwrap();
        watcher.watcher = notify::recommended_watcher(move |event| {
            let _ = observed.send(event);
        })
        .unwrap();
        let watcher = watcher.refresh(service.clone()).await.unwrap();
        service.catalog.lock().as_mut().unwrap().workspaces.insert(
            "parent".into(),
            CatalogRow {
                repo_root: parent.clone(),
                mirror_exposed: false,
                availability: Availability::Ready,
                internal: false,
            },
        );
        // When that existing parent becomes a project:
        let watcher = watcher.refresh(service.clone()).await.unwrap();
        assert_eq!(watcher.paths.get(&parent), Some(&false));
        assert_eq!(watcher.paths.get(&parent.join(".git")), Some(&false));
        assert_eq!(
            watcher.paths.get(&parent.join(".git/refs/heads")),
            Some(&true)
        );
        // 1) A deep working-tree file edit must NOT be in the watched set.
        let edited_source = source_file.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            std::fs::write(edited_source, b"fn main() { println!(\"hi\"); }\n").unwrap();
            Ok(())
        })
        .await
        .unwrap();
        // 2) Updating `.git/HEAD` MUST be observed.
        let changed_head = head_file.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            std::fs::write(changed_head, b"ref: refs/heads/feature\n").unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(Ok(event)) = events.recv().await {
                    if event.paths.contains(&head_file) {
                        break;
                    }
                }
            }
        })
        .await;
        // Then real native notification reaches the observer; clean up before asserting.
        drop(watcher);
        drop(service);
        ferryx_foundation::blocking::run_blocking(move || {
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
        eprintln!(
            "A12_WATCH_PROMOTION root_removed=true watcher_dropped=true observed={}",
            result.is_ok()
        );
        assert!(
            result.is_ok(),
            "promoted project watch missed .git/HEAD change"
        );
    }

    #[tokio::test]
    async fn refresh_survives_registered_projects_whose_paths_are_gone() {
        // Given one live project plus registrations whose root, or root and parent, vanished.
        let (root, service, live, vanished_parent) =
            ferryx_foundation::blocking::run_blocking(|| {
                let root = tempfile::tempdir().unwrap();
                let base = std::fs::canonicalize(root.path()).unwrap();
                let live = base.join("live");
                std::fs::create_dir_all(&live).unwrap();
                let vanished_parent = base.join("vanished/parent");
                let service = Arc::new(DaemonWorkspaceService::new(
                    crate::worktree::WorkspaceRegistry::new(),
                    root.path().join("data/catalog"),
                ));
                let row = |repo_root: PathBuf| CatalogRow {
                    repo_root,
                    mirror_exposed: false,
                    availability: Availability::Ready,
                    internal: false,
                };
                let mut catalog = service.catalog.lock();
                let workspaces = &mut catalog.as_mut().unwrap().workspaces;
                workspaces.insert("live".into(), row(live.clone()));
                workspaces.insert("root-gone".into(), row(base.join("root-gone")));
                workspaces.insert("parent-gone".into(), row(vanished_parent.join("gone")));
                drop(catalog);
                Ok((root, service, live, vanished_parent))
            })
            .await
            .unwrap();
        // When the native watch set is refreshed.
        let refreshed = WorkspaceWatch::new()
            .unwrap()
            .refresh(service.clone())
            .await;
        let (watched_live, watched_vanished) = match &refreshed {
            Ok(watch) => (
                watch.paths.get(&live).copied(),
                watch.paths.contains_key(&vanished_parent),
            ),
            Err(_) => (None, false),
        };
        drop(refreshed);
        drop(service);
        ferryx_foundation::blocking::run_blocking(move || {
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
        // Then missing paths are skipped and the live project root is watched non-recursively.
        assert_eq!(
            watched_live,
            Some(false),
            "live project root must stay watched non-recursively"
        );
        assert!(!watched_vanished, "a vanished parent must never be watched");
    }

    #[test]
    fn is_noise_path_filters_build_cache_and_worktree_trees_below_watched_root() {
        let root = PathBuf::from("/tmp/build/workspace");
        let roots = vec![root.clone()];
        for dir in [
            "target",
            "node_modules",
            ".next",
            "dist",
            "build",
            ".turbo",
            ".cache",
            ".venv",
            "__pycache__",
            ".ferryx-worktrees",
            ".orca-worktrees",
        ] {
            assert!(
                is_noise_path(&roots, &root.join(dir).join("artifact")),
                "expected {dir} to be classified as noise"
            );
        }
        assert!(is_noise_path(&roots, &root.join(".git/objects/ab/1234")));
        assert!(is_noise_path(&roots, &root.join(".git/logs/HEAD")));
        assert!(is_noise_path(&roots, &root.join(".DS_Store")));
        for dir in [
            ".build",
            ".omo",
            ".openpeach-cache",
            ".gradle",
            ".swiftpm",
            ".dart_tool",
            "DerivedData",
        ] {
            assert!(
                is_noise_path(&roots, &root.join(dir).join("entry")),
                "expected {dir} to be classified as noise"
            );
        }
        for git_file in [
            ".git/index",
            ".git/index.lock",
            ".git/FETCH_HEAD",
            ".git/COMMIT_EDITMSG",
            ".git/ORIG_HEAD",
            ".git/MERGE_MSG",
            ".git/worktrees/feat/index",
            ".git/worktrees/feat/index.lock",
            ".git/worktrees/feat/logs/HEAD",
        ] {
            assert!(
                is_noise_path(&roots, &root.join(git_file)),
                "expected {git_file} to be classified as noise"
            );
        }
        // A normal file under a root whose own ancestor contains `build` must still report.
        assert!(!is_noise_path(&roots, &root.join("src/main.rs")));
        assert!(!is_noise_path(&roots, &root.join(".git/HEAD")));
        assert!(!is_noise_path(
            &roots,
            &root.join(".git/worktrees/feat/HEAD")
        ));
        assert!(!is_noise_path(
            &roots,
            &root.join(".git/worktrees/feat/gitdir")
        ));
        assert!(!is_noise_path(
            &roots,
            &root.join(".git/worktrees/feat/locked")
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn changed_debounces_paces_recovers_and_preserves_deadline_across_select_cancel() {
        let (sender, changed) = tokio::sync::mpsc::channel(1);
        let mut watch = WorkspaceWatch {
            watcher: notify::recommended_watcher(|_| {}).unwrap(),
            paths: BTreeMap::new(),
            noise_roots: Arc::new(parking_lot::RwLock::new(Vec::new())),
            changed,
            debounce: None,
            last_wakeup: None,
            refresh_slot: None,
        };
        // First wakeup after idle fires quickly near WATCH_DEBOUNCE.
        let t0 = tokio::time::Instant::now();
        sender.try_send(()).unwrap();
        watch.changed().await;
        let first_elapsed = t0.elapsed();
        assert!(
            first_elapsed >= WATCH_DEBOUNCE && first_elapsed < Duration::from_millis(250),
            "first wakeup should fire near WATCH_DEBOUNCE, got {first_elapsed:?}"
        );

        // Consecutive burst is paced to MIN_FILESYSTEM_INVALIDATION_SPACING, and select
        // cancellation mid-wait retains the scheduled deadline rather than resetting it.
        let t1 = tokio::time::Instant::now();
        sender.try_send(()).unwrap();
        tokio::select! {
            _ = watch.changed() => panic!("cooldown wakeup fired too early"),
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
        watch.changed().await;
        let second_elapsed = t1.elapsed();
        assert!(
            second_elapsed >= MIN_FILESYSTEM_INVALIDATION_SPACING
                && second_elapsed
                    < MIN_FILESYSTEM_INVALIDATION_SPACING + Duration::from_millis(250),
            "consecutive burst must respect original cooldown deadline, got {second_elapsed:?}"
        );

        // After staying idle past MIN_FILESYSTEM_INVALIDATION_SPACING, wakeup is fast again.
        tokio::time::sleep(MIN_FILESYSTEM_INVALIDATION_SPACING + Duration::from_millis(100)).await;
        let t2 = tokio::time::Instant::now();
        sender.try_send(()).unwrap();
        watch.changed().await;
        let third_elapsed = t2.elapsed();
        assert!(
            third_elapsed >= WATCH_DEBOUNCE && third_elapsed < Duration::from_millis(250),
            "idle recovery should return to WATCH_DEBOUNCE, got {third_elapsed:?}"
        );
    }
}
