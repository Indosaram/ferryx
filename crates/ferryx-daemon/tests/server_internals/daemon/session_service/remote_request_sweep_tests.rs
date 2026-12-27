use super::*;

const DAY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

fn touch(path: &Path, modified: SystemTime) {
    let file = std::fs::File::create(path).unwrap();
    file.set_modified(modified).unwrap();
}

#[test]
fn old_markers_and_orphan_locks_go_while_young_and_held_ones_stay() {
    let dir = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let old = now - 8 * DAY;
    let young = now - DAY;
    let at = |name: &str| dir.path().join(name);
    touch(&at("remote-request-old.json"), old);
    touch(&at("remote-request-old.json.lock"), old);
    touch(&at("remote-request-young.json"), young);
    touch(&at("remote-request-young.json.lock"), young);
    touch(&at("remote-request-held.json"), old);
    touch(&at("remote-request-held.json.lock"), old);
    touch(&at("remote-request-orphan.json.lock"), old);
    touch(&at("remote-sessions.json"), old);
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(at("remote-request-held.json.lock"))
        .unwrap();
    holder.lock().unwrap();

    let removed = sweep_stale_remote_requests(dir.path(), REMOTE_REQUEST_TTL, now);

    assert_eq!(removed, 3);
    assert!(!at("remote-request-old.json").exists());
    assert!(!at("remote-request-old.json.lock").exists());
    assert!(!at("remote-request-orphan.json.lock").exists());
    assert!(at("remote-request-young.json").exists());
    assert!(at("remote-request-young.json.lock").exists());
    assert!(
        at("remote-request-held.json").exists(),
        "a held lock protects its marker"
    );
    assert!(at("remote-request-held.json.lock").exists());
    assert!(
        at("remote-sessions.json").exists(),
        "other files are never touched"
    );
    drop(holder);
}

/// The resume of a session that ran in another checkout must land in that checkout: the store
/// record, not the pane's workspace, names the project. Pinned because the jail that guards a
/// caller-typed cwd used to reject the store-derived one too.
#[test]
fn a_session_store_cwd_outside_the_worktree_root_is_admitted_when_this_user_owns_it() {
    let root_dir = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root_dir.path()).unwrap();
    let outside = std::fs::canonicalize(outside_dir.path()).unwrap();
    let manager = crate::worktree::WorktreeManager::for_test_root(root.clone());
    let resolved = resolve_spawn_cwd(
        outside.to_str().unwrap(),
        &outside,
        &root,
        &manager,
        true,
        false,
    )
    .expect("a store cwd outside the worktree root is where the session ran");
    assert_eq!(resolved, outside);
}

/// The same path stays refused when the caller typed it: widening the store case must not
/// widen the workspace jail.
#[test]
fn a_caller_supplied_cwd_outside_the_worktree_root_is_still_refused() {
    let root_dir = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root_dir.path()).unwrap();
    let outside = std::fs::canonicalize(outside_dir.path()).unwrap();
    let manager = crate::worktree::WorktreeManager::for_test_root(root.clone());
    let error = resolve_spawn_cwd(
        outside.to_str().unwrap(),
        &outside,
        &root,
        &manager,
        false,
        false,
    )
    .expect_err("a cwd the caller typed must stay inside the pane's workspace root");
    assert!(error.starts_with("CWD "), "{error}");
    assert!(error.contains("outside workspace"), "{error}");
}

/// A store record that names a path this process cannot even stat is refused instead of being
/// resumed: ownership cannot be established, so the pane must not be handed the path.
#[test]
fn a_session_store_cwd_that_cannot_be_read_is_refused() {
    let root_dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root_dir.path()).unwrap();
    let manager = crate::worktree::WorktreeManager::for_test_root(root.clone());
    let gone = root.join("checkout-that-is-gone");
    let error = resolve_spawn_cwd(gone.to_str().unwrap(), &gone, &root, &manager, true, false)
        .expect_err("an unreadable store cwd cannot be proven to belong to this user");
    assert!(error.starts_with("CWD "), "{error}");
    assert!(error.contains("cannot be read"), "{error}");
}
