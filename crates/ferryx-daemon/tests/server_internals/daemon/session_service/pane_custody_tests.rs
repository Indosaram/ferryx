use super::*;
use std::collections::BTreeSet;

#[test]
fn the_daemon_custody_hooks_hold_a_managed_checkout_from_spawn_to_exit_and_restart_clears_a_crash()
{
    let (temp, manager) = crate::worktree::test_support::setup_test_repo();
    let path = manager.worktree_path_for("ws", "hooked").unwrap();
    manager
        .create_worktree(crate::worktree::CreateWorktreeOptions::new(
            "ws", "hooked", &path,
        ))
        .unwrap();
    let ledger = temp
        .path()
        .join("state")
        .join(crate::worktree::custody::PANE_LEDGER_FILE);
    let (on_spawn, on_exit) = pane_custody_callbacks(ledger.clone(), "runtime-a".into());
    let canonical = fs::canonicalize(&path).unwrap();
    let lock = || {
        crate::worktree::git_worktree_list(manager.repo_root())
            .unwrap()
            .into_iter()
            .find(|row| row.path == canonical)
            .unwrap()
            .locked
    };

    on_spawn("pane-1", &path);
    assert_eq!(lock().as_deref(), Some("ferryx:pane-1"));
    on_exit("pane-1", &path);
    assert_eq!(lock(), None);

    // The daemon dies with a pane open: its exit hook never runs, and the next start
    // releases the holder because no live session answers for it.
    on_spawn("pane-crashed", &path);
    assert_eq!(lock().as_deref(), Some("ferryx:pane-crashed"));
    let candidates = crate::worktree::custody::pane_holders(&ledger, "runtime-a").unwrap();
    assert_eq!(candidates, BTreeSet::from(["pane-crashed".to_string()]));
    crate::worktree::custody::reconcile_pane_holders(&ledger, &candidates, &BTreeSet::new(), 10)
        .unwrap();
    assert_eq!(lock(), None);

    // A pane outside every managed checkout takes no custody and records nothing.
    on_spawn("pane-primary", manager.repo_root());
    on_exit("pane-primary", manager.repo_root());
    assert!(crate::worktree::custody::pane_holders(&ledger, "runtime-a")
        .unwrap()
        .is_empty());
}
