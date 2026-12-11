//! Synchronous custody transactions. Callers on Tokio must use `ipc::run_blocking`.
use super::{git, naming, WorktreeError, WorktreeIdentity};
use crate::remote::companion_state::{CompanionStateStore, CustodyRecord};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustodyDisposition {
    Managed { holders: BTreeSet<String> },
    ExemptExternal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Holders {
    holders: BTreeSet<String>,
}

pub(crate) fn state_error(error: impl std::fmt::Display) -> WorktreeError {
    WorktreeError::Io(std::io::Error::other(error.to_string()))
}

pub(crate) fn common_dir(repo: &Path) -> Result<PathBuf, WorktreeError> {
    let value = git::run_git(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    Ok(std::fs::canonicalize(value.trim())?)
}

/// Serializes acquire/release/retire across independent manager instances and processes.
pub(crate) fn transaction(repo: &Path) -> Result<std::fs::File, WorktreeError> {
    let file = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(common_dir(repo)?.join("ferryx-custody.lock"))?;
    file.lock()?;
    Ok(file)
}

pub(crate) fn store(repo: &Path) -> Result<CompanionStateStore, WorktreeError> {
    CompanionStateStore::open(common_dir(repo)?.join("ferryx-companion-state.json"))
        .map_err(state_error)
}

fn key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn holders(store: &CompanionStateStore, path: &Path) -> Result<BTreeSet<String>, WorktreeError> {
    let snapshot = store.snapshot().map_err(state_error)?;
    let Some(record) = snapshot.worktree_custody.get(&key(path)) else {
        return Ok(BTreeSet::new());
    };
    if record.released_at_ms.is_some() { return Ok(BTreeSet::new()); }
    // Wave 1 records stored a single session ID; retain it during the upgrade.
    if record.session_id.starts_with('{') {
        serde_json::from_str::<Holders>(&record.session_id).map(|row| row.holders).map_err(state_error)
    } else {
        Ok(std::iter::once(record.session_id.clone()).filter(|id| !id.is_empty()).collect())
    }
}

fn managed(repo: &Path, path: &Path, identity: &WorktreeIdentity) -> Result<bool, WorktreeError> {
    super::WorktreeManager::format_branch_name(&identity.ws_id, &identity.slug)?;
    let repo = std::fs::canonicalize(repo)?;
    let path = std::fs::canonicalize(path)?;
    // A managed checkout sits at `<repo>/<managed dir>/<ws-id>/<slug>` for every dir naming
    // recognizes, so a repository that keeps the legacy `.orca-worktrees` layout is in custody.
    // Orca's own workspaces and the old `wt-<slug>` imports fall outside that layout.
    let in_layout = naming::all_worktree_dirs()
        .any(|dir| path == repo.join(dir).join(&identity.ws_id).join(&identity.slug));
    if !in_layout { return Ok(false); }
    let git_dir = git::run_git(&path, &["rev-parse", "--absolute-git-dir"])?;
    Ok(std::fs::canonicalize(git_dir.trim())? != common_dir(&path)?)
}

pub(crate) fn refuse_locked(repo: &Path, path: &Path) -> Result<(), WorktreeError> {
    let active = holders(&store(repo)?, path)?;
    if !active.is_empty() {
        return Err(WorktreeError::LockedByActiveSessions { session_ids: active.into_iter().collect() });
    }
    if let Some(reason) = git::git_worktree_list(repo)?.into_iter()
        .find(|row| row.path == path).and_then(|row| row.locked) {
        if let Some(holder) = naming::parse_lock_holder(&reason) {
            return Err(WorktreeError::LockedByActiveSessions { session_ids: vec![holder.to_owned()] });
        }
        return Err(WorktreeError::WorktreeLocked { path: path.to_owned(), reason });
    }
    Ok(())
}

fn publish(store: &CompanionStateStore, path: &Path, active: &BTreeSet<String>, now_ms: u64)
    -> Result<(), WorktreeError> {
    let payload = serde_json::to_string(&Holders { holders: active.clone() }).map_err(state_error)?;
    store.update(now_ms, |state| {
        let row = state.worktree_custody.entry(key(path)).or_insert_with(CustodyRecord::default);
        if row.acquired_at_ms == 0 { row.acquired_at_ms = now_ms; }
        row.session_id = payload;
        row.released_at_ms = active.is_empty().then_some(now_ms);
        row.revision += 1;
        Ok(())
    }).map_err(state_error)
}

fn update_reason(path: &Path, reason: &str) -> Result<(), WorktreeError> {
    let admin = git::run_git(path, &["rev-parse", "--absolute-git-dir"])?;
    let locked = Path::new(admin.trim()).join("locked");
    let temp = locked.with_extension("ferryx-tmp");
    std::fs::write(&temp, format!("{reason}\n"))?;
    std::fs::rename(temp, locked)?;
    Ok(())
}

pub fn acquire(repo: &Path, path: &Path, identity: &WorktreeIdentity, session_id: &str, now_ms: u64)
    -> Result<CustodyDisposition, WorktreeError> {
    if !managed(repo, path, identity)? { return Ok(CustodyDisposition::ExemptExternal); }
    if session_id.is_empty() || session_id.chars().any(char::is_control) {
        return Err(WorktreeError::InvalidNamespace { reason: "Invalid custody session ID".into() });
    }
    let _transaction = transaction(repo)?;
    let path = std::fs::canonicalize(path)?;
    let store = store(repo)?;
    let mut active = holders(&store, &path)?;
    let lock = git::git_worktree_list(repo)?.into_iter().find(|row| row.path == path)
        .ok_or_else(|| WorktreeError::WorktreeNotFound { path: path.clone() })?.locked;
    if let Some(reason) = &lock {
        let owned = naming::parse_lock_holder(reason).is_some_and(|holder| active.contains(holder));
        if !owned { return Err(WorktreeError::WorktreeLocked { path, reason: reason.clone() }); }
    }
    active.insert(session_id.to_owned());
    // Publish before touching Git: an interrupted acquire can never lose a live holder.
    publish(&store, &path, &active, now_ms)?;
    let first = active.first().ok_or_else(|| WorktreeError::ParseError("Empty custody".into()))?;
    let reason = naming::format_lock_reason(first);
    if lock.as_deref() != Some(reason.as_str()) {
        if lock.is_some() { update_reason(&path, &reason)?; }
        else { git::git_worktree_lock(repo, &path, &reason)?; }
    }
    Ok(CustodyDisposition::Managed { holders: active })
}

pub fn release(repo: &Path, path: &Path, session_id: &str, now_ms: u64)
    -> Result<CustodyDisposition, WorktreeError> {
    let _transaction = transaction(repo)?;
    let path = std::fs::canonicalize(path)?;
    let store = store(repo)?;
    let mut active = holders(&store, &path)?;
    if !active.remove(session_id) { return Ok(CustodyDisposition::ExemptExternal); }
    let lock = git::git_worktree_list(repo)?.into_iter().find(|row| row.path == path).and_then(|row| row.locked);
    if let Some(reason) = lock {
        if !naming::parse_lock_holder(&reason).is_some_and(|holder| holder == session_id || active.contains(holder)) {
            return Err(WorktreeError::WorktreeLocked { path, reason });
        }
        if active.is_empty() { git::git_worktree_unlock(repo, &path)?; }
        else if let Some(first) = active.first() { update_reason(&path, &naming::format_lock_reason(first))?; }
    } else if let Some(first) = active.first() {
        git::git_worktree_lock(repo, &path, &naming::format_lock_reason(first))?;
    }
    publish(&store, &path, &active, now_ms)?;
    Ok(CustodyDisposition::Managed { holders: active })
}

/// Absence from `live_adopted` alone is not proof of exit during a rolling handover.
pub fn reconcile(repo: &Path, live_adopted: &BTreeSet<String>, confirmed_exited: &BTreeSet<String>, now_ms: u64)
    -> Result<(), WorktreeError> {
    let snapshot = store(repo)?.snapshot().map_err(state_error)?;
    for path in snapshot.worktree_custody.keys() {
        let path = Path::new(path);
        for holder in holders(&store(repo)?, path)? {
            if confirmed_exited.contains(&holder) && !live_adopted.contains(&holder) {
                release(repo, path, &holder, now_ms)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_holders_keep_lock_until_last_release() {
        let (_temp, manager) = super::super::tests::setup_test_repo();
        let repo = manager.repo_root();
        let identity = WorktreeIdentity { ws_id: "ws".into(), slug: "task".into() };
        let path = manager.worktree_path_for("ws", "task").unwrap();
        manager.create_worktree(super::super::CreateWorktreeOptions::new("ws", "task", &path)).unwrap();
        acquire(repo, &path, &identity, "a", 1).unwrap();
        acquire(repo, &path, &identity, "b", 2).unwrap();
        release(repo, &path, "a", 3).unwrap();
        assert!(git::git_worktree_list(repo).unwrap().iter().find(|row| row.path == path).unwrap().locked.is_some());
        reconcile(repo, &BTreeSet::from(["b".into()]), &BTreeSet::from(["b".into()]), 4).unwrap();
        assert!(holders(&store(repo).unwrap(), &path).unwrap().contains("b"));
        release(repo, &path, "b", 5).unwrap();
        assert!(git::git_worktree_list(repo).unwrap().iter().find(|row| row.path == path).unwrap().locked.is_none());
    }

    #[test]
    fn primary_and_external_are_exempt() {
        let (_temp, manager) = super::super::tests::setup_test_repo();
        let identity = WorktreeIdentity { ws_id: "ws".into(), slug: "task".into() };
        assert_eq!(acquire(manager.repo_root(), manager.repo_root(), &identity, "a", 1).unwrap(), CustodyDisposition::ExemptExternal);
        // An Orca workspace checkout lives outside the repository's root jail.
        let orca = tempfile::TempDir::new().unwrap();
        let path = orca.path().join("orca/workspaces/ws/task");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        git::git_worktree_add(manager.repo_root(), &path, "orca/ws/task", None).unwrap();
        assert_eq!(acquire(manager.repo_root(), &path, &identity, "a", 1).unwrap(), CustodyDisposition::ExemptExternal);
        // The old SSH `wt-<slug>` import is not the managed `<ws-id>/<slug>` layout.
        let path = manager.repo_root().join(".orca-worktrees/wt-task");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        git::git_worktree_add(manager.repo_root(), &path, "orca/ws/imported", None).unwrap();
        assert_eq!(acquire(manager.repo_root(), &path, &identity, "a", 1).unwrap(), CustodyDisposition::ExemptExternal);
    }

    #[test]
    fn legacy_orca_layout_is_managed() {
        let (_temp, manager) = super::super::tests::setup_test_repo();
        let identity = WorktreeIdentity { ws_id: "ws".into(), slug: "legacy".into() };
        let path = manager.repo_root().join(".orca-worktrees/ws/legacy");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        git::git_worktree_add(manager.repo_root(), &path, "orca/ws/legacy", None).unwrap();
        assert!(matches!(acquire(manager.repo_root(), &path, &identity, "a", 1).unwrap(), CustodyDisposition::Managed { .. }));
        release(manager.repo_root(), &path, "a", 2).unwrap();
    }

    #[test]
    fn concurrent_acquisitions_persist_both_holders() {
        let (_temp, manager) = super::super::tests::setup_test_repo();
        let path = manager.worktree_path_for("ws", "parallel").unwrap();
        manager.create_worktree(super::super::CreateWorktreeOptions::new("ws", "parallel", &path)).unwrap();
        let repo = manager.repo_root().to_owned();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        std::thread::scope(|scope| {
            for id in ["a", "b"] {
                let barrier = barrier.clone();
                let repo = &repo;
                let path = &path;
                scope.spawn(move || {
                    barrier.wait();
                    acquire(repo, path, &WorktreeIdentity { ws_id: "ws".into(), slug: "parallel".into() }, id, 1).unwrap();
                });
            }
        });
        assert_eq!(holders(&store(&repo).unwrap(), &path).unwrap(), BTreeSet::from(["a".into(), "b".into()]));
    }
}
