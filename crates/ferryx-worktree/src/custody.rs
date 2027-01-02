//! Synchronous custody transactions. Callers on Tokio must use `ipc::run_blocking`.
use super::{git, naming, Worktree, WorktreeError, WorktreeIdentity};
use ferryx_remote_core::companion_state::{CompanionStateStore, CustodyRecord};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustodyDisposition {
    Managed { holders: BTreeSet<String> },
    ExemptExternal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Holders {
    holders: BTreeSet<String>,
}

pub fn state_error(error: impl std::fmt::Display) -> WorktreeError {
    WorktreeError::Io(std::io::Error::other(error.to_string()))
}

pub fn common_dir(repo: &Path) -> Result<PathBuf, WorktreeError> {
    let value = git::run_git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(std::fs::canonicalize(value.trim())?)
}

/// Serializes acquire/release/retire across independent manager instances and processes.
pub fn transaction(repo: &Path) -> Result<std::fs::File, WorktreeError> {
    transaction_in(&common_dir(repo)?)
}

pub(crate) fn transaction_in(common_dir: &Path) -> Result<std::fs::File, WorktreeError> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(common_dir.join("ferryx-custody.lock"))?;
    file.lock()?;
    Ok(file)
}

pub fn store(repo: &Path) -> Result<CompanionStateStore, WorktreeError> {
    store_in(&common_dir(repo)?)
}

pub(crate) fn store_in(common_dir: &Path) -> Result<CompanionStateStore, WorktreeError> {
    CompanionStateStore::open(common_dir.join("ferryx-companion-state.json")).map_err(state_error)
}

fn key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn holders(
    store: &CompanionStateStore,
    path: &Path,
) -> Result<BTreeSet<String>, WorktreeError> {
    let snapshot = store.snapshot().map_err(state_error)?;
    let Some(record) = snapshot.worktree_custody.get(&key(path)) else {
        return Ok(BTreeSet::new());
    };
    if record.released_at_ms.is_some() {
        return Ok(BTreeSet::new());
    }
    // Wave 1 records stored a single session ID; retain it during the upgrade.
    if record.session_id.starts_with('{') {
        serde_json::from_str::<Holders>(&record.session_id)
            .map(|row| row.holders)
            .map_err(state_error)
    } else {
        Ok(std::iter::once(record.session_id.clone())
            .filter(|id| !id.is_empty())
            .collect())
    }
}

fn managed(repo: &Path, path: &Path, identity: &WorktreeIdentity) -> Result<bool, WorktreeError> {
    super::WorktreeManager::format_branch_name(&identity.ws_id, &identity.slug)?;
    let repo = std::fs::canonicalize(repo)?;
    let path = std::fs::canonicalize(path)?;
    // A managed checkout sits at `<repo>/<managed dir>/<ws-id>/<slug>` for every dir naming
    // recognizes, so a repository that keeps the legacy `.orca-worktrees` layout is in custody.
    // Orca's own workspaces and the old `wt-<slug>` imports fall outside that layout.
    let in_layout = naming::all_worktree_dirs().any(|dir| {
        ferryx_foundation::util::paths_equivalent(
            &path,
            &repo.join(dir).join(&identity.ws_id).join(&identity.slug),
        )
    });
    if !in_layout {
        return Ok(false);
    }
    let git_dir = git::run_git(&path, &["rev-parse", "--absolute-git-dir"])?;
    Ok(!ferryx_foundation::util::paths_equivalent(
        &std::fs::canonicalize(git_dir.trim())?,
        &common_dir(&path)?,
    ))
}

pub fn refuse_locked(repo: &Path, path: &Path) -> Result<(), WorktreeError> {
    let common = common_dir(repo)?;
    let locked = git::git_worktree_list(repo)?
        .into_iter()
        .find(|row| ferryx_foundation::util::paths_equivalent(&row.path, path))
        .and_then(|row| row.locked);
    refuse_locked_parts(&common, path, locked.as_deref())
}

/// Same lock guard as [`refuse_locked`], reusing an already-resolved `common_dir` and `Worktree`
/// record from `git worktree list --porcelain` to avoid redundant git subprocess spawns.
pub(crate) fn refuse_locked_with_record(
    common_dir: &Path,
    record: &Worktree,
) -> Result<(), WorktreeError> {
    refuse_locked_parts(common_dir, &record.path, record.locked.as_deref())
}

fn refuse_locked_parts(
    common_dir: &Path,
    path: &Path,
    locked_reason: Option<&str>,
) -> Result<(), WorktreeError> {
    let active = holders(&store_in(common_dir)?, path)?;
    if !active.is_empty() {
        return Err(WorktreeError::LockedByActiveSessions {
            session_ids: active.into_iter().collect(),
        });
    }
    if let Some(reason) = locked_reason {
        if let Some(holder) = naming::parse_lock_holder(reason) {
            return Err(WorktreeError::LockedByActiveSessions {
                session_ids: vec![holder.to_owned()],
            });
        }
        return Err(WorktreeError::WorktreeLocked {
            path: path.to_owned(),
            reason: reason.to_owned(),
        });
    }
    Ok(())
}

fn publish(
    store: &CompanionStateStore,
    path: &Path,
    active: &BTreeSet<String>,
    now_ms: u64,
) -> Result<(), WorktreeError> {
    let payload = serde_json::to_string(&Holders {
        holders: active.clone(),
    })
    .map_err(state_error)?;
    store
        .update(now_ms, |state| {
            let row = state
                .worktree_custody
                .entry(key(path))
                .or_insert_with(CustodyRecord::default);
            if row.acquired_at_ms == 0 {
                row.acquired_at_ms = now_ms;
            }
            row.session_id = payload;
            row.released_at_ms = active.is_empty().then_some(now_ms);
            row.revision += 1;
            Ok(())
        })
        .map_err(state_error)
}

fn update_reason(path: &Path, reason: &str) -> Result<(), WorktreeError> {
    let admin = git::run_git(path, &["rev-parse", "--absolute-git-dir"])?;
    let locked = Path::new(admin.trim()).join("locked");
    let temp = locked.with_extension("ferryx-tmp");
    std::fs::write(&temp, format!("{reason}\n"))?;
    std::fs::rename(temp, locked)?;
    Ok(())
}

pub fn acquire(
    repo: &Path,
    path: &Path,
    identity: &WorktreeIdentity,
    session_id: &str,
    now_ms: u64,
) -> Result<CustodyDisposition, WorktreeError> {
    if !managed(repo, path, identity)? {
        return Ok(CustodyDisposition::ExemptExternal);
    }
    if session_id.is_empty() || session_id.chars().any(char::is_control) {
        return Err(WorktreeError::InvalidNamespace {
            reason: "Invalid custody session ID".into(),
        });
    }
    let _transaction = transaction(repo)?;
    let path = std::fs::canonicalize(path)?;
    let store = store(repo)?;
    let mut active = holders(&store, &path)?;
    let lock = git::git_worktree_list(repo)?
        .into_iter()
        .find(|row| ferryx_foundation::util::paths_equivalent(&row.path, &path))
        .ok_or_else(|| WorktreeError::WorktreeNotFound { path: path.clone() })?
        .locked;
    if let Some(reason) = &lock {
        let owned = naming::parse_lock_holder(reason).is_some_and(|holder| active.contains(holder));
        if !owned {
            return Err(WorktreeError::WorktreeLocked {
                path,
                reason: reason.clone(),
            });
        }
    }
    active.insert(session_id.to_owned());
    // Publish before touching Git: an interrupted acquire can never lose a live holder.
    publish(&store, &path, &active, now_ms)?;
    let first = active
        .first()
        .ok_or_else(|| WorktreeError::ParseError("Empty custody".into()))?;
    let reason = naming::format_lock_reason(first);
    if lock.as_deref() != Some(reason.as_str()) {
        if lock.is_some() {
            update_reason(&path, &reason)?;
        } else {
            git::git_worktree_lock(repo, &path, &reason)?;
        }
    }
    Ok(CustodyDisposition::Managed { holders: active })
}

pub fn release(
    repo: &Path,
    path: &Path,
    session_id: &str,
    now_ms: u64,
) -> Result<CustodyDisposition, WorktreeError> {
    let _transaction = transaction(repo)?;
    let path = std::fs::canonicalize(path)?;
    let store = store(repo)?;
    let mut active = holders(&store, &path)?;
    if !active.remove(session_id) {
        return Ok(CustodyDisposition::ExemptExternal);
    }
    let lock = git::git_worktree_list(repo)?
        .into_iter()
        .find(|row| ferryx_foundation::util::paths_equivalent(&row.path, &path))
        .and_then(|row| row.locked);
    if let Some(reason) = lock {
        if !naming::parse_lock_holder(&reason)
            .is_some_and(|holder| holder == session_id || active.contains(holder))
        {
            return Err(WorktreeError::WorktreeLocked { path, reason });
        }
        if active.is_empty() {
            git::git_worktree_unlock(repo, &path)?;
        } else if let Some(first) = active.first() {
            update_reason(&path, &naming::format_lock_reason(first))?;
        }
    } else if let Some(first) = active.first() {
        git::git_worktree_lock(repo, &path, &naming::format_lock_reason(first))?;
    }
    publish(&store, &path, &active, now_ms)?;
    Ok(CustodyDisposition::Managed { holders: active })
}

/// Absence from `live_adopted` alone is not proof of exit during a rolling handover.
pub fn reconcile(
    repo: &Path,
    live_adopted: &BTreeSet<String>,
    confirmed_exited: &BTreeSet<String>,
    now_ms: u64,
) -> Result<(), WorktreeError> {
    let snapshot = store(repo)?.snapshot().map_err(state_error)?;
    for path in snapshot.worktree_custody.keys() {
        let path = Path::new(path);
        // A checkout removed since it was recorded has no lock left to release, and canonicalizing
        // it would fail the whole pass for every other checkout of the repository.
        if !path.exists() {
            continue;
        }
        for holder in holders(&store(repo)?, path)? {
            if confirmed_exited.contains(&holder) && !live_adopted.contains(&holder) {
                release(repo, path, &holder, now_ms)?;
            }
        }
    }
    Ok(())
}

/// File name of the daemon's pane custody ledger, beside its other durable state.
pub const PANE_LEDGER_FILE: &str = "worktree-pane-custody.v1.json";

/// One pane's custody: the checkout it holds and the daemon runtime (its socket path) that
/// spawned it, so a development and a release daemon sharing one data directory never reconcile
/// each other's panes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PaneHold {
    owner: String,
    repo: PathBuf,
    path: PathBuf,
}

/// Every pane custody a daemon installed, by session id. Rows are written before Git is touched
/// and removed only after the release landed, so a crash at any point leaves a row the next
/// start reconciles instead of an orphaned lock.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PaneLedger {
    #[serde(default)]
    holds: BTreeMap<String, PaneHold>,
}

fn read_ledger(ledger: &Path) -> Result<PaneLedger, WorktreeError> {
    match std::fs::read(ledger) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(state_error),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PaneLedger::default()),
        Err(error) => Err(error.into()),
    }
}

/// Locked read-modify-write of the ledger, published by an atomic rename.
fn update_ledger<T>(
    ledger: &Path,
    update: impl FnOnce(&mut PaneLedger) -> T,
) -> Result<T, WorktreeError> {
    if let Some(parent) = ledger.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(ledger.with_extension("lock"))?;
    lock.lock()?;
    let mut state = read_ledger(ledger)?;
    let outcome = update(&mut state);
    let temp = ledger.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(
        &temp,
        serde_json::to_vec_pretty(&state).map_err(state_error)?,
    )?;
    std::fs::rename(&temp, ledger).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })?;
    Ok(outcome)
}

/// The managed checkout `cwd` lies in, read from the path alone (no Git): the repository root,
/// the checkout root `<repo>/<managed dir>/<ws-id>/<slug>` for any dir [`naming`] recognizes, and
/// its identity. Archive and trash directories (dot-prefixed) and paths outside that layout are
/// `None`. [`acquire`] still verifies the checkout with Git before it locks anything.
pub fn pane_checkout(cwd: &Path) -> Option<(PathBuf, PathBuf, WorktreeIdentity)> {
    let components: Vec<Component<'_>> = cwd.components().collect();
    let name = |index: usize| match components.get(index) {
        Some(Component::Normal(name)) => name.to_str().filter(|name| !name.starts_with('.')),
        _ => None,
    };
    let managed = components.iter().position(|component| {
        matches!(component, Component::Normal(name) if name.to_str().is_some_and(naming::is_worktree_dir))
    })?;
    let (ws_id, slug) = (name(managed + 1)?, name(managed + 2)?);
    let repo: PathBuf = components[..managed].iter().collect();
    let root: PathBuf = components[..managed + 3].iter().collect();
    Some((
        repo,
        root,
        WorktreeIdentity {
            ws_id: ws_id.to_owned(),
            slug: slug.to_owned(),
        },
    ))
}

/// Takes custody of the managed checkout `cwd` lies in for the pane `session_id` (lock reason
/// `ferryx:<session_id>`), recording it in `ledger` under `owner` first. A cwd outside every
/// managed checkout is `ExemptExternal` and touches nothing. Blocking.
pub fn acquire_for_pane(
    ledger: &Path,
    owner: &str,
    cwd: &Path,
    session_id: &str,
    now_ms: u64,
) -> Result<CustodyDisposition, WorktreeError> {
    let Some((repo, path, identity)) = pane_checkout(cwd) else {
        return Ok(CustodyDisposition::ExemptExternal);
    };
    if !repo.is_dir() || !path.is_dir() {
        return Ok(CustodyDisposition::ExemptExternal);
    }
    let hold = PaneHold {
        owner: owner.to_owned(),
        repo: repo.clone(),
        path: path.clone(),
    };
    update_ledger(ledger, |state| {
        state.holds.insert(session_id.to_owned(), hold)
    })?;
    match acquire(&repo, &path, &identity, session_id, now_ms) {
        // Git says it is not a managed checkout after all: nothing was published.
        Ok(CustodyDisposition::ExemptExternal) => {
            update_ledger(ledger, |state| state.holds.remove(session_id))?;
            Ok(CustodyDisposition::ExemptExternal)
        }
        // An error may follow a published holder, so the row stays for reconcile.
        other => other,
    }
}

/// Releases the custody the pane `session_id` took with [`acquire_for_pane`]; a pane with no
/// ledger row held nothing. The row goes once the release landed. Blocking.
pub fn release_for_pane(
    ledger: &Path,
    session_id: &str,
    now_ms: u64,
) -> Result<CustodyDisposition, WorktreeError> {
    let mut state = read_ledger(ledger)?;
    let Some(hold) = state.holds.remove(session_id) else {
        return Ok(CustodyDisposition::ExemptExternal);
    };
    let outcome = release_hold(&hold, session_id, now_ms)?;
    update_ledger(ledger, |state| state.holds.remove(session_id))?;
    Ok(outcome)
}

fn release_hold(
    hold: &PaneHold,
    session_id: &str,
    now_ms: u64,
) -> Result<CustodyDisposition, WorktreeError> {
    // A checkout or repository removed while the pane ran has no lock left to release.
    if !hold.repo.is_dir() || !hold.path.exists() {
        return Ok(CustodyDisposition::ExemptExternal);
    }
    release(&hold.repo, &hold.path, session_id, now_ms)
}

/// The pane sessions `owner` recorded in `ledger`. Read this before collecting the live
/// sessions for [`reconcile_pane_holders`], so a pane spawned in between is never in the set
/// reconcile may release. Blocking.
pub fn pane_holders(ledger: &Path, owner: &str) -> Result<BTreeSet<String>, WorktreeError> {
    Ok(read_ledger(ledger)?
        .holds
        .into_iter()
        .filter(|(_, hold)| hold.owner == owner)
        .map(|(id, _)| id)
        .collect())
}

/// Startup crash recovery: every pane in `candidates` (from [`pane_holders`]) that is not in
/// `live` is confirmed exited, and its custody is released through [`reconcile`] per repository,
/// so a daemon that died without running its exit hooks leaves no orphaned lock behind. A
/// repository whose pass fails keeps its rows for the next start. Returns the panes released.
/// Blocking.
pub fn reconcile_pane_holders(
    ledger: &Path,
    candidates: &BTreeSet<String>,
    live: &BTreeSet<String>,
    now_ms: u64,
) -> Result<BTreeSet<String>, WorktreeError> {
    let state = read_ledger(ledger)?;
    let mut exited_by_repo: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    for (session_id, hold) in &state.holds {
        if candidates.contains(session_id) && !live.contains(session_id) {
            exited_by_repo
                .entry(hold.repo.clone())
                .or_default()
                .insert(session_id.clone());
        }
    }
    let mut released = BTreeSet::new();
    for (repo, exited) in exited_by_repo {
        if !repo.is_dir() {
            released.extend(exited);
            continue;
        }
        match reconcile(&repo, live, &exited, now_ms) {
            Ok(()) => released.extend(exited),
            Err(error) => {
                tracing::warn!(repo = %repo.display(), %error, "Worktree custody reconcile failed; retried at the next start");
            }
        }
    }
    if !released.is_empty() {
        update_ledger(ledger, |state| {
            state
                .holds
                .retain(|session_id, _| !released.contains(session_id))
        })?;
    }
    Ok(released)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_holders_keep_lock_until_last_release() {
        let (_temp, manager) = super::super::tests::setup_test_repo();
        let repo = manager.repo_root();
        let identity = WorktreeIdentity {
            ws_id: "ws".into(),
            slug: "task".into(),
        };
        let path = manager.worktree_path_for("ws", "task").unwrap();
        manager
            .create_worktree(super::super::CreateWorktreeOptions::new(
                "ws", "task", &path,
            ))
            .unwrap();
        acquire(repo, &path, &identity, "a", 1).unwrap();
        acquire(repo, &path, &identity, "b", 2).unwrap();
        release(repo, &path, "a", 3).unwrap();
        assert!(git::git_worktree_list(repo)
            .unwrap()
            .iter()
            .find(|row| row.path == path)
            .unwrap()
            .locked
            .is_some());
        reconcile(
            repo,
            &BTreeSet::from(["b".into()]),
            &BTreeSet::from(["b".into()]),
            4,
        )
        .unwrap();
        assert!(holders(&store(repo).unwrap(), &path).unwrap().contains("b"));
        release(repo, &path, "b", 5).unwrap();
        assert!(git::git_worktree_list(repo)
            .unwrap()
            .iter()
            .find(|row| row.path == path)
            .unwrap()
            .locked
            .is_none());
    }

    #[test]
    fn primary_and_external_are_exempt() {
        let (_temp, manager) = super::super::tests::setup_test_repo();
        let identity = WorktreeIdentity {
            ws_id: "ws".into(),
            slug: "task".into(),
        };
        assert_eq!(
            acquire(manager.repo_root(), manager.repo_root(), &identity, "a", 1).unwrap(),
            CustodyDisposition::ExemptExternal
        );
        // An Orca workspace checkout lives outside the repository's root jail.
        let orca = tempfile::TempDir::new().unwrap();
        let path = orca.path().join("orca/workspaces/ws/task");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        git::git_worktree_add(manager.repo_root(), &path, "orca/ws/task", None).unwrap();
        assert_eq!(
            acquire(manager.repo_root(), &path, &identity, "a", 1).unwrap(),
            CustodyDisposition::ExemptExternal
        );
        // The old SSH `wt-<slug>` import is not the managed `<ws-id>/<slug>` layout.
        let path = manager.repo_root().join(".orca-worktrees/wt-task");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        git::git_worktree_add(manager.repo_root(), &path, "orca/ws/imported", None).unwrap();
        assert_eq!(
            acquire(manager.repo_root(), &path, &identity, "a", 1).unwrap(),
            CustodyDisposition::ExemptExternal
        );
    }

    #[test]
    fn legacy_orca_layout_is_managed() {
        let (_temp, manager) = super::super::tests::setup_test_repo();
        let identity = WorktreeIdentity {
            ws_id: "ws".into(),
            slug: "legacy".into(),
        };
        let path = manager.repo_root().join(".orca-worktrees/ws/legacy");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        git::git_worktree_add(manager.repo_root(), &path, "orca/ws/legacy", None).unwrap();
        assert!(matches!(
            acquire(manager.repo_root(), &path, &identity, "a", 1).unwrap(),
            CustodyDisposition::Managed { .. }
        ));
        release(manager.repo_root(), &path, "a", 2).unwrap();
    }

    #[test]
    fn concurrent_acquisitions_persist_both_holders() {
        let (_temp, manager) = super::super::tests::setup_test_repo();
        let path = manager.worktree_path_for("ws", "parallel").unwrap();
        manager
            .create_worktree(super::super::CreateWorktreeOptions::new(
                "ws", "parallel", &path,
            ))
            .unwrap();
        let repo = manager.repo_root().to_owned();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        std::thread::scope(|scope| {
            for id in ["a", "b"] {
                let barrier = barrier.clone();
                let repo = &repo;
                let path = &path;
                scope.spawn(move || {
                    barrier.wait();
                    acquire(
                        repo,
                        path,
                        &WorktreeIdentity {
                            ws_id: "ws".into(),
                            slug: "parallel".into(),
                        },
                        id,
                        1,
                    )
                    .unwrap();
                });
            }
        });
        assert_eq!(
            holders(&store(&repo).unwrap(), &path).unwrap(),
            BTreeSet::from(["a".into(), "b".into()])
        );
    }

    fn lock_reason(repo: &Path, path: &Path) -> Option<String> {
        let path = std::fs::canonicalize(path).unwrap();
        git::git_worktree_list(repo)
            .unwrap()
            .into_iter()
            .find(|row| row.path == path)
            .unwrap()
            .locked
    }

    #[test]
    fn pane_hooks_lock_the_checkout_for_the_session_and_release_it_on_exit() {
        let (temp, manager) = super::super::tests::setup_test_repo();
        let repo = manager.repo_root();
        let path = manager.worktree_path_for("ws", "pane").unwrap();
        manager
            .create_worktree(super::super::CreateWorktreeOptions::new(
                "ws", "pane", &path,
            ))
            .unwrap();
        let ledger = temp.path().join("data").join(PANE_LEDGER_FILE);
        let cwd = path.join("src");
        std::fs::create_dir_all(&cwd).unwrap();

        let (found_repo, found_root, identity) =
            pane_checkout(&cwd).expect("a cwd inside the checkout resolves it");
        assert_eq!(
            (
                found_root.as_path(),
                identity.ws_id.as_str(),
                identity.slug.as_str()
            ),
            (path.as_path(), "ws", "pane")
        );
        assert_eq!(
            std::fs::canonicalize(found_repo).unwrap(),
            std::fs::canonicalize(repo).unwrap()
        );

        let acquired = acquire_for_pane(&ledger, "daemon-a", &cwd, "pane-1", 1).unwrap();
        assert_eq!(
            acquired,
            CustodyDisposition::Managed {
                holders: BTreeSet::from(["pane-1".into()])
            }
        );
        assert_eq!(lock_reason(repo, &path).as_deref(), Some("ferryx:pane-1"));
        assert_eq!(
            pane_holders(&ledger, "daemon-a").unwrap(),
            BTreeSet::from(["pane-1".into()])
        );

        release_for_pane(&ledger, "pane-1", 2).unwrap();
        assert_eq!(lock_reason(repo, &path), None);
        assert!(pane_holders(&ledger, "daemon-a").unwrap().is_empty());
        // A second exit, or the exit of a pane that never held anything, is a no-op.
        assert_eq!(
            release_for_pane(&ledger, "pane-1", 3).unwrap(),
            CustodyDisposition::ExemptExternal
        );

        // The primary checkout and any directory outside the managed layout are clean no-ops.
        assert_eq!(
            acquire_for_pane(&ledger, "daemon-a", repo, "pane-2", 4).unwrap(),
            CustodyDisposition::ExemptExternal
        );
        assert!(pane_checkout(
            &repo
                .join(naming::WORKTREE_DIR)
                .join(".trash")
                .join("ws")
                .join("pane-1")
        )
        .is_none());
        assert!(pane_holders(&ledger, "daemon-a").unwrap().is_empty());
    }

    #[test]
    fn startup_reconcile_releases_only_the_panes_a_crashed_daemon_left_behind() {
        let (temp, manager) = super::super::tests::setup_test_repo();
        let repo = manager.repo_root();
        let path = manager.worktree_path_for("ws", "crash").unwrap();
        manager
            .create_worktree(super::super::CreateWorktreeOptions::new(
                "ws", "crash", &path,
            ))
            .unwrap();
        let ledger = temp.path().join("data").join(PANE_LEDGER_FILE);
        // The daemon died with both panes holding the checkout; neither exit hook ran.
        acquire_for_pane(&ledger, "daemon-a", &path, "pane-dead", 1).unwrap();
        acquire_for_pane(&ledger, "daemon-a", &path, "pane-live", 2).unwrap();
        // Another daemon runtime (a development build) holds it too.
        acquire_for_pane(&ledger, "daemon-b", &path, "pane-other", 3).unwrap();
        assert!(lock_reason(repo, &path).is_some());

        let candidates = pane_holders(&ledger, "daemon-a").unwrap();
        assert_eq!(
            candidates,
            BTreeSet::from(["pane-dead".into(), "pane-live".into()])
        );
        let live = BTreeSet::from(["pane-live".to_string()]);
        let released = reconcile_pane_holders(&ledger, &candidates, &live, 4).unwrap();
        assert_eq!(released, BTreeSet::from(["pane-dead".into()]));
        assert_eq!(
            holders(
                &store(repo).unwrap(),
                &std::fs::canonicalize(&path).unwrap()
            )
            .unwrap(),
            BTreeSet::from(["pane-live".into(), "pane-other".into()])
        );
        assert_eq!(
            pane_holders(&ledger, "daemon-a").unwrap(),
            BTreeSet::from(["pane-live".into()])
        );

        // Once every pane is gone the checkout is unlocked.
        let all = BTreeSet::from(["pane-live".to_string(), "pane-other".to_string()]);
        reconcile_pane_holders(&ledger, &all, &BTreeSet::new(), 5).unwrap();
        assert_eq!(lock_reason(repo, &path), None);
        assert!(pane_holders(&ledger, "daemon-b").unwrap().is_empty());
    }
}
