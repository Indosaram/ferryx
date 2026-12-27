//! Worktree custody, anchored checkpoint, `.worktreeinclude` hydration, isolated Land, git PATH
//! shim, attribution hook template and host-resource races, exercised against real temporary
//! git repositories through the crate's public API only.
//!
//! Every repository is created inside a `TempDir`; nothing reads or writes the user's `HOME`,
//! global git config, shell profiles or data directory. No test sleeps: ordering comes from
//! sequential calls, injected millisecond clocks and the Land IO seam.

#[allow(unused_imports)]
use crate::support::hermetic_home;
use ferryx_lib::attribution::NOTES_REF;
use ferryx_lib::daemon::git_shim_install::{
    bypass_log_path, classify_login_shell_git, git_shims_dir, install_git_shims, resolve_real_git,
    ShimPathStatus,
};
use ferryx_lib::daemon::resource_usage::{
    macos_pressure_level, parse_linux_psi_memory, MemoryPressureLevel, ResourceSampler,
    MEMORY_PRESSURE_UNAVAILABLE,
};
use ferryx_lib::ipc::github_pr_write::{
    CallerOrigin, WriteAction, WriteConfirmation, WriteLedger, AUTONOMOUS_MERGE_FORBIDDEN,
};
use ferryx_lib::ipc::{IpcError, IpcErrorCode};
use ferryx_lib::remote::companion_state::CompanionStateStore;
use ferryx_lib::remote::machine_protocol::{GitWriteOp, GitWriteReceipt, GitWriteStatus};
use ferryx_lib::ssh::helper_runtime::{git_hook_stage, git_shim_stage};
use ferryx_lib::worktree::checkpoint::{
    create_checkpoint, delete_checkpoint, list_checkpoints, restore_checkpoint,
    validate_checkpoint_ref, CHECKPOINT_REF_PREFIX,
};
use ferryx_lib::worktree::custody::{self, CustodyDisposition};
use ferryx_lib::worktree::hydrate::{
    hydrate_worktree, hydrate_worktree_with, HydrateOptions, HydrationMethod, WORKTREE_INCLUDE_FILE,
};
use ferryx_lib::worktree::land::{
    land, run_land_git, GitRun, GitRunError, LandIo, LandProgress, LandRequest, LandResult,
    LandStage, LAND_TMP_DIR,
};
use ferryx_lib::worktree::naming::{
    WORKTREE_ARCHIVE_DIR, WORKTREE_DIR, WORKTREE_TRASH_DIR, WORKTREE_TRASH_RETENTION_DAYS,
};
use ferryx_lib::worktree::{
    git_worktree_add, git_worktree_list, run_git, CreateWorktreeOptions, RetirementState,
    RetirementTier, WorktreeError, WorktreeIdentity, WorktreeManager,
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

const DAY_MS: u64 = 86_400_000;
const IDENTITY: [&str; 6] = [
    "-c",
    "user.name=Ferryx",
    "-c",
    "user.email=test@ferryx.invalid",
    "-c",
    "commit.gpgsign=false",
];

// ---------------------------------------------------------------------------------------------
// Shared git helpers
// ---------------------------------------------------------------------------------------------

/// `git <args>` with the test identity and signing disabled; panics with git's stderr on failure.
fn git(cwd: &Path, args: &[&str]) -> String {
    let mut full: Vec<&str> = IDENTITY.to_vec();
    full.extend_from_slice(args);
    run_git(cwd, &full).unwrap_or_else(|error| panic!("git {args:?} in {}: {error}", cwd.display()))
}

fn commit(cwd: &Path, file: &str, text: &str, message: &str) -> String {
    fs::write(cwd.join(file), text).unwrap();
    git(cwd, &["add", "--", file]);
    git(cwd, &["commit", "-q", "--no-gpg-sign", "-m", message]);
    git(cwd, &["rev-parse", "HEAD"]).trim().to_string()
}

/// A primary checkout on `main` with one commit and a repository-local identity.
fn init_primary(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    for (key, value) in [
        ("user.name", "Ferryx"),
        ("user.email", "test@ferryx.invalid"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        git(path, &["config", key, value]);
    }
    commit(path, "README.md", "# base\n", "base");
}

/// A real temp root so macOS `/var` -> `/private/var` never splits path comparisons. Windows
/// keeps the plain path: `canonicalize` there yields a `\\?\` verbatim path git does not accept.
fn real_dir(path: &Path) -> PathBuf {
    if cfg!(windows) {
        path.to_path_buf()
    } else {
        fs::canonicalize(path).unwrap()
    }
}

fn canonical_temp() -> (TempDir, PathBuf) {
    let temp = TempDir::new().unwrap();
    let root = real_dir(temp.path());
    (temp, root)
}

fn managed_repo() -> (TempDir, WorktreeManager) {
    let (temp, root) = canonical_temp();
    let repo = root.join("repo");
    init_primary(&repo);
    let settings = repo.join(".git").join("ferryx-test-worktree-settings.json");
    let manager = WorktreeManager::new(&repo).with_settings_path(Some(settings));
    (temp, manager)
}

fn checkout(manager: &WorktreeManager, slug: &str) -> PathBuf {
    let path = manager.worktree_path_for("ws", slug).unwrap();
    manager
        .create_worktree(CreateWorktreeOptions::new("ws", slug, &path))
        .unwrap();
    path
}

fn lock_of(repo: &Path, path: &Path) -> Option<String> {
    git_worktree_list(repo)
        .unwrap()
        .into_iter()
        .find(|row| row.path == path)
        .unwrap_or_else(|| panic!("{} is not a registered worktree", path.display()))
        .locked
}

/// The object a ref points at, or `None` when the ref does not exist.
fn resolve_ref(repo: &Path, reference: &str) -> Option<String> {
    match run_git(repo, &["rev-parse", "--verify", "--quiet", reference]) {
        Ok(oid) => Some(oid.trim().to_string()),
        Err(WorktreeError::GitError { code: Some(1), .. }) => None,
        Err(error) => panic!("rev-parse {reference}: {error}"),
    }
}

fn holders(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_string()).collect()
}

// ---------------------------------------------------------------------------------------------
// Worktree custody and retirement
// ---------------------------------------------------------------------------------------------

#[test]
fn multi_holder_custody_survives_handover_and_blocks_deletion_until_the_last_holder_exits() {
    let (_temp, manager) = managed_repo();
    let repo = manager.repo_root().to_path_buf();
    let path = checkout(&manager, "handover");
    let identity = WorktreeIdentity {
        ws_id: "ws".into(),
        slug: "handover".into(),
    };

    assert_eq!(
        custody::acquire(&repo, &path, &identity, "pane-a", 1).unwrap(),
        CustodyDisposition::Managed {
            holders: holders(&["pane-a"])
        }
    );
    assert_eq!(
        custody::acquire(&repo, &path, &identity, "pane-b", 2).unwrap(),
        CustodyDisposition::Managed {
            holders: holders(&["pane-a", "pane-b"])
        }
    );
    assert!(
        lock_of(&repo, &path).is_some(),
        "an acquired worktree carries a git lock"
    );

    // One pane exits: the other still holds custody, so the lock stays.
    assert_eq!(
        custody::release(&repo, &path, "pane-a", 3).unwrap(),
        CustodyDisposition::Managed {
            holders: holders(&["pane-b"])
        }
    );
    assert!(lock_of(&repo, &path).is_some());
    match manager.delete_worktree_and_branch_destructive(&path, true) {
        Err(WorktreeError::LockedByActiveSessions { session_ids }) => {
            assert_eq!(session_ids, vec!["pane-b".to_string()]);
        }
        other => panic!("a held worktree must refuse deletion, got {other:?}"),
    }
    assert!(
        path.exists(),
        "a refused deletion leaves the checkout in place"
    );

    // A rolling handover: the holder is still adopted by the new daemon, so it is not released
    // even though the old daemon reported it gone.
    custody::reconcile(&repo, &holders(&["pane-b"]), &holders(&["pane-b"]), 4).unwrap();
    assert!(
        lock_of(&repo, &path).is_some(),
        "a live adopted holder is never reaped"
    );

    // Confirmed exit with no live adoption releases the last holder and unlocks.
    custody::reconcile(&repo, &BTreeSet::new(), &holders(&["pane-b"]), 5).unwrap();
    assert_eq!(lock_of(&repo, &path), None);
    assert_eq!(
        custody::release(&repo, &path, "pane-b", 6).unwrap(),
        CustodyDisposition::ExemptExternal,
        "releasing an absent holder is a no-op"
    );

    // With no holders left the deletion goes through (clean + merged -> trash tier).
    manager
        .delete_worktree_and_branch_destructive(&path, false)
        .unwrap();
    assert!(!path.exists());
}

#[test]
fn concurrent_custody_acquisitions_keep_every_holder() {
    let (_temp, manager) = managed_repo();
    let repo = manager.repo_root().to_path_buf();
    let path = checkout(&manager, "parallel");
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for id in ["p1", "p2", "p3", "p4"] {
            let (repo, path, barrier) = (&repo, &path, &barrier);
            scope.spawn(move || {
                barrier.wait();
                let identity = WorktreeIdentity {
                    ws_id: "ws".into(),
                    slug: "parallel".into(),
                };
                custody::acquire(repo, path, &identity, id, 1).unwrap();
            });
        }
    });
    let identity = WorktreeIdentity {
        ws_id: "ws".into(),
        slug: "parallel".into(),
    };
    assert_eq!(
        custody::acquire(&repo, &path, &identity, "p5", 2).unwrap(),
        CustodyDisposition::Managed {
            holders: holders(&["p1", "p2", "p3", "p4", "p5"])
        }
    );
    for (index, id) in ["p1", "p2", "p3", "p4", "p5"].into_iter().enumerate() {
        assert!(lock_of(&repo, &path).is_some());
        custody::release(&repo, &path, id, 3 + index as u64).unwrap();
    }
    assert_eq!(lock_of(&repo, &path), None);
}

#[test]
fn primary_and_external_checkouts_are_exempt_from_custody() {
    let (_temp, manager) = managed_repo();
    let repo = manager.repo_root().to_path_buf();
    let identity = WorktreeIdentity {
        ws_id: "ws".into(),
        slug: "task".into(),
    };

    assert_eq!(
        custody::acquire(&repo, &repo, &identity, "pane", 1).unwrap(),
        CustodyDisposition::ExemptExternal
    );
    assert_eq!(
        lock_of(&repo, &repo),
        None,
        "the primary checkout is never locked"
    );

    // An Orca-style checkout outside the repository root jail.
    let (_external_temp, external_root) = canonical_temp();
    let external = external_root
        .join("orca")
        .join("workspaces")
        .join("ws")
        .join("task");
    fs::create_dir_all(external.parent().unwrap()).unwrap();
    git_worktree_add(&repo, &external, "orca/ws/task", None).unwrap();
    assert_eq!(
        custody::acquire(&repo, &external, &identity, "pane", 2).unwrap(),
        CustodyDisposition::ExemptExternal
    );
    assert_eq!(
        lock_of(&repo, &external),
        None,
        "an external checkout is never locked"
    );
}

#[test]
fn dirty_archive_and_clean_trash_retire_restore_and_purge_with_pinned_refs() {
    let (_temp, manager) = managed_repo();
    let repo = manager.repo_root().to_path_buf();
    let path = checkout(&manager, "retire");
    fs::write(path.join("untracked.txt"), "keep me\n").unwrap();

    manager
        .delete_worktree_and_branch_destructive(&path, false)
        .unwrap();
    let archived = manager.retired_worktrees().unwrap().pop().unwrap();
    assert_eq!(archived.tier, RetirementTier::Archive);
    assert_eq!(archived.state, RetirementState::Archived);
    assert!(archived.dirty);
    assert_eq!(archived.auto_purge_at_ms, None);
    assert!(archived
        .retired_path
        .starts_with(repo.join(WORKTREE_DIR).join(WORKTREE_ARCHIVE_DIR)));
    let pin = format!("refs/ferryx/retired/{}", archived.id);
    assert_eq!(
        resolve_ref(&repo, &pin).as_deref(),
        Some(archived.head_sha.as_str())
    );
    assert!(!path.exists());

    manager
        .sweep_expired_trash(archived.retired_at_ms + 365 * DAY_MS)
        .unwrap();
    assert_eq!(
        fs::read_to_string(archived.retired_path.join("untracked.txt")).unwrap(),
        "keep me\n",
        "a dirty archive survives a year of trash sweeps"
    );

    manager.restore_retired_worktree(&archived.id).unwrap();
    assert_eq!(
        fs::read_to_string(path.join("untracked.txt")).unwrap(),
        "keep me\n"
    );
    assert_eq!(
        resolve_ref(&repo, &pin),
        None,
        "restore drops the retirement pin"
    );
    assert!(manager.retired_worktrees().unwrap().is_empty());
    let restored = git_worktree_list(&repo)
        .unwrap()
        .into_iter()
        .find(|row| row.path == path)
        .unwrap();
    assert_eq!(restored.branch, archived.branch);
    assert_eq!(restored.head, archived.head_sha);
    assert_eq!(restored.locked, None);

    fs::remove_file(path.join("untracked.txt")).unwrap();
    manager.safe_delete(&path).unwrap();
    let trashed = manager.retired_worktrees().unwrap().pop().unwrap();
    assert_eq!(trashed.tier, RetirementTier::Trash);
    assert!(trashed
        .retired_path
        .starts_with(repo.join(WORKTREE_DIR).join(WORKTREE_TRASH_DIR)));
    assert_eq!(
        trashed.auto_purge_at_ms,
        Some(trashed.retired_at_ms + WORKTREE_TRASH_RETENTION_DAYS * DAY_MS)
    );
    assert!(git_worktree_list(&repo)
        .unwrap()
        .iter()
        .any(|row| row.path == trashed.retired_path));
    let trash_pin = format!("refs/ferryx/retired/{}", trashed.id);
    assert_eq!(
        resolve_ref(&repo, &trash_pin).as_deref(),
        Some(trashed.head_sha.as_str())
    );

    manager
        .sweep_expired_trash(trashed.auto_purge_at_ms.unwrap() - 1)
        .unwrap();
    assert!(
        trashed.retired_path.exists(),
        "trash survives until its expiry"
    );
    manager.purge_retired_worktree(&trashed.id).unwrap();
    assert!(!trashed.retired_path.exists());
    assert_eq!(
        resolve_ref(&repo, &trash_pin),
        None,
        "purge drops the retirement pin"
    );
    assert!(manager.retired_worktrees().unwrap().is_empty());
    git(&repo, &["worktree", "prune"]);
    assert_eq!(
        git_worktree_list(&repo).unwrap().len(),
        1,
        "only the primary checkout remains"
    );
}

// ---------------------------------------------------------------------------------------------
// Anchored checkpoints
// ---------------------------------------------------------------------------------------------

#[test]
fn anchored_checkpoint_keeps_the_index_survives_gc_and_restores_tracked_and_untracked_files() {
    let (_temp, root) = canonical_temp();
    let primary = root.join("primary");
    init_primary(&primary);
    commit(&primary, "tracked.txt", "v1\n", "tracked");
    fs::write(primary.join("tracked.txt"), "v2\n").unwrap();
    fs::write(primary.join("staged.txt"), "staged\n").unwrap();
    git(&primary, &["add", "staged.txt"]);
    fs::write(primary.join("untracked.txt"), "untracked\n").unwrap();
    let index_before = fs::read(primary.join(".git").join("index")).unwrap();
    let head_before = git(&primary, &["rev-parse", "HEAD"]);

    let checkpoint = create_checkpoint(&primary, "before risky edit", 1_700_000_000_000).unwrap();
    assert_eq!(
        checkpoint.ref_name,
        format!("{CHECKPOINT_REF_PREFIX}{}", checkpoint.id)
    );
    validate_checkpoint_ref(&checkpoint.ref_name).unwrap();
    assert_eq!(checkpoint.parent_oid.as_deref(), Some(head_before.trim()));
    assert_eq!(
        fs::read(primary.join(".git").join("index")).unwrap(),
        index_before,
        "creating a checkpoint never writes the live index"
    );
    assert_eq!(git(&primary, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(
        git(&primary, &["stash", "list"]),
        "",
        "a checkpoint is not a stash"
    );

    // Lose the work, then collect every unreachable object.
    fs::write(primary.join("tracked.txt"), "v3 clobbered\n").unwrap();
    fs::remove_file(primary.join("untracked.txt")).unwrap();
    fs::write(primary.join("stray.txt"), "stray\n").unwrap();
    git(&primary, &["gc", "--quiet", "--prune=now"]);
    let tree_spec = format!("{}^{{tree}}", checkpoint.commit_oid);
    git(&primary, &["cat-file", "-e", tree_spec.as_str()]);
    let listed = list_checkpoints(&primary, Some(primary.as_path())).unwrap();
    assert!(
        listed.iter().any(|row| row.ref_name == checkpoint.ref_name),
        "{listed:?}"
    );

    restore_checkpoint(&primary, &checkpoint.ref_name).unwrap();
    assert_eq!(
        fs::read_to_string(primary.join("tracked.txt")).unwrap(),
        "v2\n"
    );
    assert_eq!(
        fs::read_to_string(primary.join("staged.txt")).unwrap(),
        "staged\n"
    );
    assert_eq!(
        fs::read_to_string(primary.join("untracked.txt")).unwrap(),
        "untracked\n"
    );
    assert!(
        !primary.join("stray.txt").exists(),
        "files the checkpoint lacks are removed"
    );
    assert_eq!(
        fs::read(primary.join(".git").join("index")).unwrap(),
        index_before,
        "restoring a checkpoint never writes the live index"
    );

    delete_checkpoint(&primary, &checkpoint.ref_name).unwrap();
    assert!(list_checkpoints(&primary, None).unwrap().is_empty());
    delete_checkpoint(&primary, &checkpoint.ref_name).unwrap();
}

#[test]
fn checkpoint_refs_outside_the_namespace_or_checkout_are_refused() {
    let (_temp, root) = canonical_temp();
    let primary = root.join("primary");
    init_primary(&primary);
    let main_before = git(&primary, &["rev-parse", "refs/heads/main"]);

    for bad in [
        "refs/heads/main",
        "refs/notes/ferryx",
        "refs/ferryx/retired/ws-task-1",
        "refs/ferryx/checkpoints/../../heads/main",
        "refs/ferryx/checkpoints/1-ABCDEF00",
        "refs/ferryx/checkpoints/1-abc",
        "-refs/ferryx/checkpoints/1-00000000",
        "",
    ] {
        assert!(
            matches!(
                validate_checkpoint_ref(bad),
                Err(WorktreeError::InvalidNamespace { .. })
            ),
            "{bad:?} must be refused"
        );
        assert!(
            restore_checkpoint(&primary, bad).is_err(),
            "{bad:?} must not restore"
        );
        assert!(
            delete_checkpoint(&primary, bad).is_err(),
            "{bad:?} must not delete"
        );
    }
    assert_eq!(
        git(&primary, &["rev-parse", "refs/heads/main"]),
        main_before
    );

    // A checkpoint taken from the primary cannot be restored into another checkout.
    let checkpoint = create_checkpoint(&primary, "primary", 1).unwrap();
    let linked = root.join("linked");
    git(
        &primary,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );
    fs::write(linked.join("linked-only.txt"), "linked\n").unwrap();
    assert!(matches!(
        restore_checkpoint(&linked, &checkpoint.ref_name),
        Err(WorktreeError::InvalidNamespace { .. })
    ));
    assert!(linked.join("linked-only.txt").exists());
}

// ---------------------------------------------------------------------------------------------
// `.worktreeinclude` hydration
// ---------------------------------------------------------------------------------------------

const INCLUDE_TEXT: &str = "# local state a new worktree needs\n\
.env\n\
node_modules/\n\
config/local/*.json\n\
README.md\n\
missing-file\n\
link-in\n\
link-out\n\
../escape\n\
/abs/path\n\
C:/Windows/system.ini\n\
C:\\Windows\\system.ini\n\
\\\\server\\share\\secret\n\
.git\n\
sub/.git/config\n\
!negated\n";

const REFUSED_PATTERNS: [&str; 8] = [
    "../escape",
    "/abs/path",
    "C:/Windows/system.ini",
    "C:\\Windows\\system.ini",
    "\\\\server\\share\\secret",
    ".git",
    "sub/.git/config",
    "!negated",
];

/// A primary checkout with untracked local state, a dirty tracked README and (on Unix) one
/// contained and one escaping symlink.
fn hydration_primary(root: &Path) -> PathBuf {
    let primary = root.join("primary");
    init_primary(&primary);
    fs::write(primary.join("README.md"), "# primary local edit\n").unwrap();
    fs::write(primary.join(WORKTREE_INCLUDE_FILE), INCLUDE_TEXT).unwrap();
    fs::write(primary.join(".env"), "TOKEN=placeholder\n").unwrap();
    fs::create_dir_all(primary.join("node_modules").join("pkg")).unwrap();
    fs::write(
        primary.join("node_modules").join("pkg").join("index.js"),
        "module.exports = 1;\n",
    )
    .unwrap();
    fs::create_dir_all(primary.join("config").join("local")).unwrap();
    fs::write(
        primary.join("config").join("local").join("a.json"),
        "{\"a\":1}\n",
    )
    .unwrap();
    fs::write(
        primary.join("config").join("local").join("b.txt"),
        "not matched\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        let outside = root.join("outside-secret.txt");
        fs::write(&outside, "outside\n").unwrap();
        std::os::unix::fs::symlink(".env", primary.join("link-in")).unwrap();
        std::os::unix::fs::symlink(&outside, primary.join("link-out")).unwrap();
    }
    primary
}

fn linked_worktree(primary: &Path, path: &Path, branch: &str) {
    git(
        primary,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            path.to_str().unwrap(),
        ],
    );
}

#[test]
fn worktreeinclude_copy_fallback_hydrates_and_rejects_unsafe_entries() {
    let (_temp, root) = canonical_temp();
    let primary = hydration_primary(&root);
    let dest = root.join("wt-copy");
    linked_worktree(&primary, &dest, "copy");
    let primary_env = fs::read(primary.join(".env")).unwrap();

    let options = HydrateOptions {
        allow_cow: false,
        ..HydrateOptions::default()
    };
    let report = hydrate_worktree_with(&primary, &dest, &options).unwrap();

    assert_eq!(report.method, Some(HydrationMethod::CopyFallback));
    assert_eq!(fs::read(dest.join(".env")).unwrap(), primary_env);
    assert_eq!(
        fs::read_to_string(dest.join("node_modules").join("pkg").join("index.js")).unwrap(),
        "module.exports = 1;\n"
    );
    assert_eq!(
        fs::read_to_string(dest.join("config").join("local").join("a.json")).unwrap(),
        "{\"a\":1}\n"
    );
    assert!(!dest.join("config").join("local").join("b.txt").exists());
    for hydrated in [".env", "node_modules", "config/local/a.json"] {
        assert!(
            report.hydrated.iter().any(|row| row == hydrated),
            "{hydrated} in {report:?}"
        );
    }
    assert!(report.copied_entries >= 3, "{report:?}");
    // A tracked file the checkout already has is never overwritten by the primary's edit.
    assert!(report.skipped_existing >= 1, "{report:?}");
    assert_eq!(
        fs::read_to_string(dest.join("README.md")).unwrap(),
        "# base\n"
    );
    assert!(
        report
            .skipped_missing
            .iter()
            .any(|row| row == "missing-file"),
        "{report:?}"
    );

    for refused in REFUSED_PATTERNS {
        assert!(
            report.rejected.iter().any(|issue| issue.path == refused),
            "{refused:?} must be rejected: {:?}",
            report.rejected
        );
    }
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(!report.truncated);
    assert!(!root.join("escape").exists());

    #[cfg(unix)]
    {
        assert_eq!(
            fs::read_link(dest.join("link-in")).unwrap(),
            PathBuf::from(".env")
        );
        assert!(
            report
                .rejected
                .iter()
                .any(|issue| issue.path == "link-out" && issue.reason.contains("escapes")),
            "{:?}",
            report.rejected
        );
        assert!(
            fs::symlink_metadata(dest.join("link-out")).is_err(),
            "an escaping symlink is never recreated"
        );
    }

    // The primary checkout is only read.
    assert_eq!(fs::read(primary.join(".env")).unwrap(), primary_env);
    assert_eq!(
        fs::read_to_string(primary.join("README.md")).unwrap(),
        "# primary local edit\n"
    );
}

#[test]
fn worktreeinclude_reports_the_platform_cow_method_or_copy_fallback() {
    let (_temp, root) = canonical_temp();
    let primary = hydration_primary(&root);
    let dest = root.join("wt-cow");
    linked_worktree(&primary, &dest, "cow");

    let report = hydrate_worktree(&primary, &dest).unwrap();
    let platform_cow = if cfg!(target_os = "macos") {
        Some(HydrationMethod::Clonefile)
    } else if cfg!(target_os = "linux") {
        Some(HydrationMethod::Reflink)
    } else {
        None
    };
    let method = report
        .method
        .expect("files were copied, so a method is reported");
    assert!(
        method == HydrationMethod::CopyFallback || Some(method) == platform_cow,
        "{method:?} is neither this platform's CoW method ({platform_cow:?}) nor the fallback"
    );
    assert_eq!(
        fs::read(dest.join(".env")).unwrap(),
        fs::read(primary.join(".env")).unwrap()
    );

    // Hydrating again copies nothing new and overwrites nothing.
    fs::write(dest.join(".env"), "TOKEN=worktree-owned\n").unwrap();
    let again = hydrate_worktree(&primary, &dest).unwrap();
    assert_eq!(again.copied_entries, 0, "{again:?}");
    assert_eq!(
        fs::read_to_string(dest.join(".env")).unwrap(),
        "TOKEN=worktree-owned\n"
    );

    // The primary checkout itself is never a hydration target.
    assert!(hydrate_worktree(&primary, &primary).is_err());
}

// ---------------------------------------------------------------------------------------------
// Isolated `--reference` Land
// ---------------------------------------------------------------------------------------------

const REPO_ID: &str = "ws1/ws1/feat";
const BRANCH: &str = "ferryx/ws1/feat";

struct LandFixture {
    dir: TempDir,
    bare: PathBuf,
    primary: PathBuf,
    worktree: PathBuf,
    managed: PathBuf,
    store: CompanionStateStore,
}

/// A bare origin; a primary checkout with tracked, staged and untracked edits plus a local
/// `refs/notes/ferryx` note and a real anchored checkpoint; a managed agent worktree.
fn land_fixture() -> LandFixture {
    let dir = TempDir::new().unwrap();
    let base = real_dir(dir.path());
    let bare = base.join("remote.git");
    git(
        &base,
        &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
    );
    let primary = base.join("primary");
    init_primary(&primary);
    git(
        &primary,
        &["remote", "add", "origin", bare.to_str().unwrap()],
    );
    fs::create_dir_all(primary.join(".git").join("info")).unwrap();
    fs::write(
        primary.join(".git").join("info").join("exclude"),
        ".ferryx-worktrees/\n",
    )
    .unwrap();
    commit(&primary, "shared.txt", "one\ntwo\nthree\n", "shared");
    git(&primary, &["push", "-q", "origin", "main"]);
    let managed = primary.join(WORKTREE_DIR);
    let worktree = managed.join("ws1").join("feat");
    git(
        &primary,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            BRANCH,
            worktree.to_str().unwrap(),
        ],
    );

    fs::write(primary.join("shared.txt"), "one\ntwo\nthree\nlocal edit\n").unwrap();
    fs::write(primary.join("staged.txt"), "staged\n").unwrap();
    git(&primary, &["add", "staged.txt"]);
    fs::write(primary.join("untracked.txt"), "untracked\n").unwrap();
    git(
        &primary,
        &[
            "notes",
            "--ref",
            "ferryx",
            "add",
            "-m",
            "private note",
            "HEAD",
        ],
    );
    create_checkpoint(&primary, "pre-land", 1_700_000_000_000).unwrap();

    let store =
        CompanionStateStore::open(base.join("state").join("team-machine-state.v1.json")).unwrap();
    LandFixture {
        dir,
        bare,
        primary,
        worktree,
        managed,
        store,
    }
}

/// Raw bytes of the primary checkout's dirty files, live index and HEAD, plus its `main` ref.
fn primary_fingerprint(fx: &LandFixture) -> Vec<(String, Vec<u8>)> {
    let mut prints: Vec<(String, Vec<u8>)> = [
        "shared.txt",
        "staged.txt",
        "untracked.txt",
        ".git/index",
        ".git/HEAD",
    ]
    .iter()
    .map(|name| (name.to_string(), fs::read(fx.primary.join(name)).unwrap()))
    .collect();
    prints.push((
        "main".into(),
        git(&fx.primary, &["rev-parse", "refs/heads/main"]).into_bytes(),
    ));
    prints
}

fn advance_remote(fx: &LandFixture, label: &str, file: &str, text: &str) -> String {
    let base = real_dir(fx.dir.path());
    let clone = base.join(format!("upstream-{label}"));
    git(
        &base,
        &[
            "clone",
            "-q",
            fx.bare.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    let sha = commit(&clone, file, text, label);
    git(&clone, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    sha
}

fn remote_main(fx: &LandFixture) -> String {
    git(&fx.bare, &["rev-parse", "refs/heads/main"])
        .trim()
        .to_string()
}

fn confirm(fx: &LandFixture, request_id: &str) -> WriteConfirmation {
    let mut confirmation = WriteConfirmation {
        repo_id: REPO_ID.into(),
        head_branch: BRANCH.into(),
        base_branch: "main".into(),
        expected_head_sha: git(&fx.worktree, &["rev-parse", "HEAD"]).trim().to_string(),
        action: WriteAction::Land,
        request_id: request_id.into(),
        pr_number: None,
        confirmation_digest: String::new(),
    };
    confirmation.confirmation_digest = confirmation.canonical_digest();
    confirmation
}

#[derive(Default)]
struct RecordingIo<'a> {
    argv: RefCell<Vec<Vec<String>>>,
    stages: RefCell<Vec<LandStage>>,
    pushes: Cell<usize>,
    landed: Cell<usize>,
    before_push: Option<Box<dyn Fn(usize) + 'a>>,
    indeterminate: bool,
}

impl LandIo for RecordingIo<'_> {
    fn progress(&self, progress: &LandProgress) {
        self.stages.borrow_mut().push(progress.stage);
    }

    fn observe(&self, argv: &[String]) {
        self.argv.borrow_mut().push(argv.to_vec());
    }

    fn push(&self, clone: &Path, argv: &[String]) -> Result<GitRun, GitRunError> {
        let attempt = self.pushes.get();
        self.pushes.set(attempt + 1);
        if let Some(hook) = &self.before_push {
            hook(attempt);
        }
        if self.indeterminate {
            return Err(GitRunError::Timeout);
        }
        run_land_git(clone, argv, None, Duration::from_secs(120))
    }

    fn landed(&self, _receipt: &GitWriteReceipt) {
        self.landed.set(self.landed.get() + 1);
    }
}

fn run_land(
    fx: &LandFixture,
    confirmation: &WriteConfirmation,
    origin: &CallerOrigin,
    io: &RecordingIo<'_>,
) -> Result<LandResult, IpcError> {
    let ledger = WriteLedger {
        store: &fx.store,
        repo_id: REPO_ID.into(),
        now_ms: 1_000,
    };
    land(
        &LandRequest {
            worktree: &fx.worktree,
            managed_root: &fx.managed,
            confirmation,
            origin,
            approvals: None,
            check_command: None,
        },
        &ledger,
        io,
    )
}

/// No forcing argv, no private refs on the bare remote, no temporary clone left behind.
fn assert_clean_land(fx: &LandFixture, io: &RecordingIo<'_>) {
    for argv in io.argv.borrow().iter() {
        for arg in argv {
            assert!(
                !arg.starts_with("--force")
                    && arg != "-f"
                    && !arg.starts_with('+')
                    && !arg.contains(":+"),
                "forcing argv {argv:?}"
            );
        }
    }
    let remote_refs = git(&fx.bare, &["for-each-ref", "--format=%(refname)"]);
    assert!(!remote_refs.contains(NOTES_REF), "{remote_refs}");
    assert!(!remote_refs.contains("refs/notes/"), "{remote_refs}");
    assert!(
        !remote_refs.contains(CHECKPOINT_REF_PREFIX),
        "{remote_refs}"
    );
    assert!(!remote_refs.contains("refs/ferryx/"), "{remote_refs}");
    assert!(
        !fx.managed.join(LAND_TMP_DIR).exists(),
        "the temporary Land clone must be removed"
    );
    // The private refs are still local to the primary.
    assert!(git(
        &fx.primary,
        &["for-each-ref", "--format=%(refname)", NOTES_REF]
    )
    .contains(NOTES_REF));
    assert!(!git(
        &fx.primary,
        &["for-each-ref", "--format=%(refname)", CHECKPOINT_REF_PREFIX]
    )
    .is_empty());
}

fn claimed(fx: &LandFixture, request_id: &str) -> bool {
    fx.store
        .snapshot()
        .unwrap()
        .git_write_receipts
        .contains_key(&format!("land:{request_id}"))
}

#[test]
fn land_succeeds_without_touching_the_dirty_primary_or_publishing_private_refs() {
    let fx = land_fixture();
    let first = commit(&fx.worktree, "a.txt", "a\n", "feature a");
    let second = commit(&fx.worktree, "b.txt", "b\n", "feature b");
    advance_remote(&fx, "upstream", "upstream.txt", "upstream\n");
    let before = primary_fingerprint(&fx);
    let io = RecordingIo::default();

    let result = run_land(&fx, &confirm(&fx, "land-ok"), &CallerOrigin::Desktop, &io).unwrap();
    let LandResult::Landed {
        receipt,
        replayed_shas,
        push_attempts,
        ..
    } = &result
    else {
        panic!("{result:?}");
    };
    assert_eq!(replayed_shas, &vec![first, second]);
    assert_eq!(*push_attempts, 1);
    assert_eq!(receipt.op, GitWriteOp::Land);
    assert_eq!(receipt.status, GitWriteStatus::Applied);
    assert_eq!(
        receipt.resulting_head.as_deref(),
        Some(remote_main(&fx).as_str())
    );
    assert_eq!(
        git(&fx.bare, &["log", "--format=%s", "main"])
            .lines()
            .collect::<Vec<_>>(),
        vec!["feature b", "feature a", "upstream", "shared", "base"]
    );
    assert_eq!(
        primary_fingerprint(&fx),
        before,
        "the primary checkout must be byte-identical"
    );
    assert_eq!(io.landed.get(), 1);
    assert_eq!(io.stages.borrow().last(), Some(&LandStage::Landed));
    assert_clean_land(&fx, &io);
}

#[test]
fn land_conflict_pushes_nothing_and_leaves_the_primary_byte_identical() {
    let fx = land_fixture();
    let offending = commit(
        &fx.worktree,
        "shared.txt",
        "one\ntwo feature\nthree\n",
        "feature edit",
    );
    let later = commit(&fx.worktree, "later.txt", "later\n", "feature later");
    advance_remote(
        &fx,
        "upstream-edit",
        "shared.txt",
        "one\ntwo upstream\nthree\n",
    );
    let upstream = remote_main(&fx);
    let before = primary_fingerprint(&fx);
    let io = RecordingIo::default();

    let result = run_land(
        &fx,
        &confirm(&fx, "land-conflict"),
        &CallerOrigin::Desktop,
        &io,
    )
    .unwrap();
    assert_eq!(
        result,
        LandResult::Conflict {
            offending_sha: offending,
            conflicting_paths: vec!["shared.txt".into()],
            remaining_shas: vec![later],
            upstream_head: upstream.clone(),
        }
    );
    assert_eq!(remote_main(&fx), upstream);
    assert_eq!(io.pushes.get(), 0);
    assert_eq!(
        primary_fingerprint(&fx),
        before,
        "the primary checkout must be byte-identical"
    );
    assert!(
        !claimed(&fx, "land-conflict"),
        "nothing was written, so the claim is released"
    );
    assert_clean_land(&fx, &io);
}

#[test]
fn land_push_race_is_refetched_and_lands_on_retry() {
    let fx = land_fixture();
    commit(&fx.worktree, "feature.txt", "feature\n", "feature");
    let before = primary_fingerprint(&fx);
    let io = RecordingIo {
        before_push: Some(Box::new(|attempt: usize| {
            if attempt == 0 {
                advance_remote(&fx, "race", "race.txt", "race\n");
            }
        })),
        ..RecordingIo::default()
    };

    let result = run_land(&fx, &confirm(&fx, "land-race"), &CallerOrigin::Desktop, &io).unwrap();
    let LandResult::Landed { push_attempts, .. } = &result else {
        panic!("{result:?}");
    };
    assert_eq!(*push_attempts, 2);
    assert_eq!(io.pushes.get(), 2);
    assert!(io.stages.borrow().contains(&LandStage::RaceRetry));
    assert_eq!(
        git(&fx.bare, &["log", "--format=%s", "main"])
            .lines()
            .collect::<Vec<_>>(),
        vec!["feature", "race", "shared", "base"]
    );
    assert_eq!(
        primary_fingerprint(&fx),
        before,
        "the primary checkout must be byte-identical"
    );
    assert_clean_land(&fx, &io);
}

#[test]
fn land_refuses_hub_autonomy_before_running_git() {
    let fx = land_fixture();
    commit(&fx.worktree, "feature.txt", "feature\n", "feature");
    let upstream = remote_main(&fx);
    let io = RecordingIo::default();

    let error = run_land(
        &fx,
        &confirm(&fx, "land-hub"),
        &CallerOrigin::HubAutonomous,
        &io,
    )
    .unwrap_err();
    assert_eq!(
        serde_json::to_value(&error.code).unwrap(),
        AUTONOMOUS_MERGE_FORBIDDEN
    );
    assert!(
        io.argv.borrow().is_empty(),
        "a refused caller spawns no git"
    );
    assert_eq!(io.pushes.get(), 0);
    assert_eq!(remote_main(&fx), upstream);
    assert!(!claimed(&fx, "land-hub"));
    assert!(!fx.managed.join(LAND_TMP_DIR).exists());
}

#[test]
fn land_outcome_unknown_is_terminal_and_never_retried() {
    let fx = land_fixture();
    commit(&fx.worktree, "feature.txt", "feature\n", "feature");
    let upstream = remote_main(&fx);
    let before = primary_fingerprint(&fx);
    let confirmation = confirm(&fx, "land-unknown");
    let io = RecordingIo {
        indeterminate: true,
        ..RecordingIo::default()
    };

    let error = run_land(&fx, &confirmation, &CallerOrigin::Desktop, &io).unwrap_err();
    assert_eq!(error.code, IpcErrorCode::OperationOutcomeUnknown);
    assert_eq!(io.pushes.get(), 1, "an indeterminate push is never retried");
    assert_eq!(remote_main(&fx), upstream);
    assert!(fx.store.snapshot().unwrap().git_write_receipts["land:land-unknown"].outcome_unknown);
    assert_eq!(primary_fingerprint(&fx), before);
    assert_clean_land(&fx, &io);

    let again = RecordingIo::default();
    let error = run_land(&fx, &confirmation, &CallerOrigin::Desktop, &again).unwrap_err();
    assert_eq!(error.code, IpcErrorCode::OperationOutcomeUnknown);
    assert_eq!(again.pushes.get(), 0);
    assert!(
        again.argv.borrow().is_empty(),
        "a terminal unknown runs no git"
    );
}

// ---------------------------------------------------------------------------------------------
// git PATH shim
// ---------------------------------------------------------------------------------------------

/// Every file and directory below `root`, relative.
fn tree(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            out.push(path.strip_prefix(root).unwrap().to_path_buf());
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                stack.push(path);
            }
        }
    }
    out.sort();
    out
}

fn assert_no_dotfiles(home: &Path) {
    for rel in tree(home) {
        for component in rel.components() {
            let name = component.as_os_str().to_string_lossy();
            assert!(
                !name.starts_with('.'),
                "staging wrote a dotfile under HOME: {}",
                rel.display()
            );
        }
    }
}

#[test]
fn git_shim_staging_writes_no_dotfiles_and_preserves_a_foreign_git() {
    let (_temp, home) = canonical_temp();
    let data = home.join("ferryx-data");
    let runtime = home.join("ferryx-runtime");
    let shims = git_shims_dir(&data);
    let log = bypass_log_path(&runtime);

    let expected_files = if cfg!(windows) { 2 } else { 1 };
    assert_eq!(install_git_shims(&shims, &log).unwrap(), expected_files);
    assert_eq!(
        install_git_shims(&shims, &log).unwrap(),
        0,
        "staging is idempotent"
    );
    assert_no_dotfiles(&home);
    for rc in [
        ".zshenv",
        ".zprofile",
        ".zlogin",
        ".zshrc",
        ".bashrc",
        ".bash_profile",
        ".profile",
    ] {
        assert!(!home.join(rc).exists(), "{rc} must never be written");
    }
    let names: Vec<_> = git_shim_stage::render_git_shims("", cfg!(windows))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    for name in &names {
        let body = fs::read_to_string(shims.join(name)).unwrap();
        assert!(git_shim_stage::is_ferryx_shim(&body), "{name}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(shims.join(git_shim_stage::POSIX_SHIM_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    // A foreign `git` without the Ferryx marker is never replaced, on either platform's layout.
    let foreign = home.join("foreign-shims");
    fs::create_dir_all(&foreign).unwrap();
    let foreign_body = "#!/bin/sh\nexec /usr/bin/git \"$@\"\n";
    fs::write(foreign.join("git"), foreign_body).unwrap();
    assert_eq!(
        git_shim_stage::stage_git_shims(&foreign, "", false).unwrap(),
        0
    );
    assert_eq!(
        fs::read_to_string(foreign.join("git")).unwrap(),
        foreign_body
    );
    assert!(!git_shim_stage::is_ferryx_shim(foreign_body));

    // The real git a pane's `FERRYX_REAL_GIT` carries is never the shim itself.
    let mut paths = vec![shims.clone()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path_var = std::env::join_paths(paths).unwrap();
    let real = resolve_real_git(&path_var, &shims).expect("a real git is installed on PATH");
    assert!(!real.starts_with(&shims), "{}", real.display());
}

#[test]
fn git_shim_templates_are_marked_portable_and_bounded() {
    let posix = git_shim_stage::render_posix_shim("/run/ferryx/git-guard-bypass.log");
    assert!(posix.starts_with(&format!("#!/bin/sh\n{}", git_shim_stage::SCRIPT_MARKER)));
    for bashism in [
        "[[",
        "declare ",
        "local ",
        "=(",
        "BASH_SOURCE",
        "$'",
        "function ",
    ] {
        assert!(!posix.contains(bashism), "the POSIX shim uses {bashism}");
    }
    assert!(posix.contains(&format!("-gt {}", git_shim_stage::RECURSION_LIMIT)));
    assert!(posix.contains(&format!("exit {}", git_shim_stage::BLOCKED_EXIT_CODE)));
    let cmd = git_shim_stage::render_windows_cmd_shim(r"C:\Ferryx\git-guard-bypass.log");
    assert!(git_shim_stage::is_ferryx_shim(&cmd));
    assert!(
        !cmd.replace("\r\n", "").contains('\n'),
        "git.cmd must use CRLF only"
    );
    assert!(git_shim_stage::is_ferryx_shim(
        &git_shim_stage::render_windows_ps1_shim("")
    ));
}

#[test]
fn login_shell_path_order_classifier_names_the_first_git() {
    let shim = Path::new("/home/dev/.local/share/ferryx/shims");
    assert_eq!(
        classify_login_shell_git("/home/dev/.local/share/ferryx/shims/git\n", shim, false),
        ShimPathStatus::InOrder {
            path: PathBuf::from("/home/dev/.local/share/ferryx/shims/git")
        }
    );
    // Profile noise first; the last absolute line is the `command -v git` answer.
    assert_eq!(
        classify_login_shell_git("welcome back\n/usr/bin/git\n", shim, false),
        ShimPathStatus::Reordered {
            expected: shim.join("git"),
            actual: PathBuf::from("/usr/bin/git")
        }
    );
    assert_eq!(
        classify_login_shell_git("", shim, false),
        ShimPathStatus::NotFound
    );
    assert_eq!(
        classify_login_shell_git("git: not found\n", shim, false),
        ShimPathStatus::NotFound
    );

    let windows_shim = Path::new(r"C:\Users\dev\AppData\Local\Ferryx\shims");
    assert!(matches!(
        classify_login_shell_git(
            "C:\\Users\\Dev\\AppData\\Local\\Ferryx\\shims\\git.cmd\r\nC:\\Program Files\\Git\\cmd\\git.exe\r\n",
            windows_shim,
            true,
        ),
        ShimPathStatus::InOrder { .. }
    ));
    match classify_login_shell_git(
        "C:\\Program Files\\Git\\cmd\\git.exe\r\n",
        windows_shim,
        true,
    ) {
        ShimPathStatus::Reordered { actual, .. } => {
            assert_eq!(
                actual,
                PathBuf::from("C:\\Program Files\\Git\\cmd\\git.exe")
            );
        }
        other => panic!("{other:?}"),
    }
}

#[cfg(unix)]
mod posix_shim {
    use super::*;
    use ferryx_lib::daemon::git_shim_install::probe_login_shell_git;
    use std::process::{Command, Output, Stdio};

    struct ShimHost {
        _temp: TempDir,
        root: PathBuf,
        shim: PathBuf,
        log: PathBuf,
        path_var: std::ffi::OsString,
    }

    fn shim_host() -> ShimHost {
        let (temp, root) = canonical_temp();
        let runtime = root.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        let shims = git_shims_dir(&root.join("data"));
        let log = bypass_log_path(&runtime);
        install_git_shims(&shims, &log).unwrap();
        let mut paths = vec![shims.clone()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path_var = std::env::join_paths(paths).unwrap();
        ShimHost {
            _temp: temp,
            root,
            shim: shims.join(git_shim_stage::POSIX_SHIM_NAME),
            log,
            path_var,
        }
    }

    /// Runs the staged shim the way a pane's `PATH` lookup would, as an agent with no terminal.
    /// `sh <shim>` keeps `$0` the shim path without exec'ing a freshly written file.
    fn shim(host: &ShimHost, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = Command::new("/bin/sh");
        command.arg(&host.shim).args(args).current_dir(cwd);
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy().into_owned();
            if name.starts_with("GIT_") || name.starts_with("FERRYX_") {
                command.env_remove(&name);
            }
        }
        command
            .env("PATH", &host.path_var)
            .env("FERRYX_AGENT_TOOL", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.output().unwrap()
    }

    fn code(output: &Output) -> i32 {
        output
            .status
            .code()
            .unwrap_or_else(|| panic!("killed by a signal: {output:?}"))
    }

    /// A dirty primary (tracked edit + untracked file) and a dirty linked worktree.
    fn dirty_repos(host: &ShimHost) -> (PathBuf, PathBuf) {
        let primary = host.root.join("primary");
        init_primary(&primary);
        commit(&primary, "tracked.txt", "committed\n", "tracked");
        let linked = host.root.join("linked");
        git(
            &primary,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                linked.to_str().unwrap(),
            ],
        );
        fs::write(primary.join("tracked.txt"), "primary edit\n").unwrap();
        fs::write(primary.join("untracked.txt"), "untracked\n").unwrap();
        fs::write(linked.join("tracked.txt"), "linked edit\n").unwrap();
        fs::write(linked.join("scratch.txt"), "scratch\n").unwrap();
        (primary, linked)
    }

    #[test]
    fn dirty_primary_blocks_destructive_commands_with_exit_126() {
        let host = shim_host();
        let (primary, _linked) = dirty_repos(&host);
        let primary_arg = primary.to_str().unwrap();
        let cases: Vec<(PathBuf, Vec<&str>)> = vec![
            (primary.clone(), vec!["reset", "--hard"]),
            (primary.clone(), vec!["stash"]),
            (primary.clone(), vec!["stash", "push"]),
            (primary.clone(), vec!["clean", "-fd"]),
            (primary.clone(), vec!["checkout", "--", "tracked.txt"]),
            (primary.clone(), vec!["restore", "tracked.txt"]),
            (
                host.root.clone(),
                vec!["-C", primary_arg, "reset", "--hard"],
            ),
            (host.root.clone(), vec!["-C", primary_arg, "clean", "-fd"]),
        ];
        for (cwd, args) in &cases {
            let output = shim(&host, cwd, args, &[]);
            assert_eq!(
                code(&output),
                git_shim_stage::BLOCKED_EXIT_CODE,
                "git {args:?}: {output:?}"
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("FERRYX_GIT_GUARD=off"),
                "{output:?}"
            );
        }
        assert_eq!(
            fs::read_to_string(primary.join("tracked.txt")).unwrap(),
            "primary edit\n"
        );
        assert_eq!(
            fs::read_to_string(primary.join("untracked.txt")).unwrap(),
            "untracked\n"
        );
        assert_eq!(git(&primary, &["stash", "list"]), "");
    }

    #[test]
    fn safe_forms_clean_primaries_linked_worktrees_and_the_bypass_are_allowed() {
        let host = shim_host();
        let (primary, linked) = dirty_repos(&host);

        let listed = shim(&host, &primary, &["stash", "list"], &[]);
        assert_eq!(code(&listed), 0, "{listed:?}");
        let dry = shim(&host, &primary, &["clean", "-nd"], &[]);
        assert_eq!(code(&dry), 0, "{dry:?}");
        assert!(String::from_utf8_lossy(&dry.stdout).contains("untracked.txt"));
        assert!(
            primary.join("untracked.txt").exists(),
            "a dry run removes nothing"
        );
        let status = shim(&host, &primary, &["status", "--porcelain"], &[]);
        assert_eq!(code(&status), 0, "{status:?}");

        // A dirty linked worktree is the agent's own sandbox.
        let reset = shim(&host, &linked, &["reset", "--hard"], &[]);
        assert_eq!(code(&reset), 0, "{reset:?}");
        assert_eq!(
            fs::read_to_string(linked.join("tracked.txt")).unwrap(),
            "committed\n"
        );
        let clean = shim(&host, &linked, &["clean", "-fd"], &[]);
        assert_eq!(code(&clean), 0, "{clean:?}");
        assert!(!linked.join("scratch.txt").exists());

        // The explicit bypass runs the real git and leaves a breadcrumb.
        let bypass = shim(
            &host,
            &primary,
            &["checkout", "--", "tracked.txt"],
            &[("FERRYX_GIT_GUARD", "off")],
        );
        assert_eq!(code(&bypass), 0, "{bypass:?}");
        assert_eq!(
            fs::read_to_string(primary.join("tracked.txt")).unwrap(),
            "committed\n"
        );
        let crumb = fs::read_to_string(&host.log).unwrap();
        assert!(
            crumb.lines().any(|line| line.ends_with(" checkout")),
            "{crumb}"
        );
        assert!(
            !crumb.contains("tracked.txt"),
            "the breadcrumb records the subcommand only"
        );

        // A clean primary passes even a hard reset.
        fs::remove_file(primary.join("untracked.txt")).unwrap();
        let clean_reset = shim(&host, &primary, &["reset", "--hard"], &[]);
        assert_eq!(code(&clean_reset), 0, "{clean_reset:?}");
    }

    #[test]
    fn recursion_beyond_the_limit_exits_126() {
        let host = shim_host();
        let limit = git_shim_stage::RECURSION_LIMIT.to_string();
        let below = (git_shim_stage::RECURSION_LIMIT - 1).to_string();
        let allowed = shim(
            &host,
            &host.root,
            &["version"],
            &[("FERRYX_GIT_SHIM_DEPTH", below.as_str())],
        );
        assert_eq!(code(&allowed), 0, "{allowed:?}");
        let refused = shim(
            &host,
            &host.root,
            &["version"],
            &[("FERRYX_GIT_SHIM_DEPTH", limit.as_str())],
        );
        assert_eq!(
            code(&refused),
            git_shim_stage::BLOCKED_EXIT_CODE,
            "{refused:?}"
        );
        assert!(String::from_utf8_lossy(&refused.stderr).contains("recursion depth limit"));
        let absurd = shim(
            &host,
            &host.root,
            &["version"],
            &[("FERRYX_GIT_SHIM_DEPTH", "99999")],
        );
        assert_eq!(
            code(&absurd),
            git_shim_stage::BLOCKED_EXIT_CODE,
            "{absurd:?}"
        );
    }

    #[test]
    fn login_shell_probe_answers_without_writing_profiles() {
        let host = shim_host();
        let home = host.root.join("home");
        fs::create_dir_all(&home).unwrap();
        let shims = host.shim.parent().unwrap().to_path_buf();
        let env = vec![
            ("HOME".to_string(), home.to_string_lossy().into_owned()),
            (
                "PATH".to_string(),
                host.path_var.to_string_lossy().into_owned(),
            ),
        ];
        let status =
            probe_login_shell_git(Path::new("/bin/sh"), &env, &shims, Duration::from_secs(60));
        match &status {
            ShimPathStatus::InOrder { path } => assert_eq!(path, &host.shim),
            // A system login profile may rebuild PATH; the check reports it instead of editing it.
            ShimPathStatus::Reordered { expected, .. } => assert_eq!(expected, &host.shim),
            ShimPathStatus::NotFound => {}
            ShimPathStatus::Unavailable { .. } => panic!("the probe could not run: {status:?}"),
        }
        assert!(
            tree(&home).is_empty(),
            "the probe wrote into HOME: {:?}",
            tree(&home)
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Attribution hook templates
// ---------------------------------------------------------------------------------------------

#[test]
fn attribution_hooks_cover_every_client_hook_and_never_push_notes() {
    let standard = [
        "applypatch-msg",
        "pre-applypatch",
        "post-applypatch",
        "pre-commit",
        "pre-merge-commit",
        "prepare-commit-msg",
        "commit-msg",
        "post-commit",
        "pre-rebase",
        "post-checkout",
        "post-merge",
        "pre-push",
        "pre-auto-gc",
        "post-rewrite",
        "sendemail-validate",
        "fsmonitor-watchman",
        "p4-changelist",
        "p4-prepare-changelist",
        "p4-post-changelist",
        "p4-pre-submit",
        "post-index-change",
        "reference-transaction",
    ];
    let names: BTreeSet<&str> = git_hook_stage::CLIENT_HOOKS.iter().copied().collect();
    assert_eq!(names.len(), 22);
    assert_eq!(names, standard.iter().copied().collect::<BTreeSet<_>>());
    assert_eq!(NOTES_REF, "refs/notes/ferryx");

    for hook in git_hook_stage::CLIENT_HOOKS {
        let script = git_hook_stage::render_hook_script(hook, "/opt/ferryx/bin/ferryx", false);
        assert!(script.starts_with("#!/bin/sh\n"), "{hook}");
        assert!(script.contains(git_hook_stage::SCRIPT_MARKER), "{hook}");
        assert!(git_hook_stage::is_ferryx_hook(&script), "{hook}");
        assert!(
            script.contains("if [ \"${FERRYX_GIT_HOOK_ACTIVE:-0}\" = \"1\" ]; then exit 0; fi\nexport FERRYX_GIT_HOOK_ACTIVE=1\n"),
            "{hook} lacks the recursion guard"
        );
        for bashism in [
            "[[",
            "declare ",
            "local ",
            "=(",
            "BASH_SOURCE",
            "$'",
            "function ",
        ] {
            assert!(!script.contains(bashism), "{hook} uses {bashism}");
        }
        assert!(
            !script.replace("pre-push", "").contains("push"),
            "{hook} must never push (notes stay local)"
        );
        assert_eq!(
            script.contains("notes --ref=ferryx add"),
            hook == "post-commit",
            "{hook}"
        );
    }

    let (_temp, root) = canonical_temp();
    let dir = root.join("git-hooks");
    let exe = "/opt/ferryx/bin/ferryx";
    assert_eq!(
        git_hook_stage::stage_git_hooks(&dir, exe, false).unwrap(),
        22
    );
    assert_eq!(
        git_hook_stage::stage_git_hooks(&dir, exe, false).unwrap(),
        0,
        "staging is idempotent"
    );
    assert_eq!(tree(&dir).len(), 22, "no temporary files are left behind");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for hook in git_hook_stage::CLIENT_HOOKS {
            assert_eq!(
                fs::metadata(dir.join(hook)).unwrap().permissions().mode() & 0o777,
                0o755,
                "{hook}"
            );
        }
    }
    let foreign = "#!/bin/sh\necho repository-owned\n";
    fs::write(dir.join("pre-commit"), foreign).unwrap();
    assert_eq!(
        git_hook_stage::stage_git_hooks(&dir, exe, false).unwrap(),
        0
    );
    assert_eq!(fs::read_to_string(dir.join("pre-commit")).unwrap(), foreign);
}

// ---------------------------------------------------------------------------------------------
// Host resource snapshot
// ---------------------------------------------------------------------------------------------

#[test]
fn memory_pressure_is_never_fabricated_as_nominal() {
    let (_temp, root) = canonical_temp();
    let snapshot = ResourceSampler::new().sample_host(&root);
    let named = snapshot
        .unavailable
        .iter()
        .any(|name| name == MEMORY_PRESSURE_UNAVAILABLE);
    assert_eq!(
        snapshot.memory_pressure.is_none(),
        named,
        "a missing pressure level is named in `unavailable` exactly when it is None: {snapshot:?}"
    );
    assert_eq!(MEMORY_PRESSURE_UNAVAILABLE, "memory_pressure");

    // Unreadable or unknown readings stay `None` instead of defaulting to `Nominal`.
    assert_eq!(parse_linux_psi_memory(""), None);
    assert_eq!(
        parse_linux_psi_memory("full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"),
        None
    );
    assert_eq!(parse_linux_psi_memory("some avg10=NaN avg60=0.00\n"), None);
    assert_eq!(parse_linux_psi_memory("some avg10=-1.0\n"), None);
    assert_eq!(
        parse_linux_psi_memory("some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"),
        Some(MemoryPressureLevel::Nominal)
    );
    assert_eq!(macos_pressure_level(0), None);
    assert_eq!(macos_pressure_level(3), None);
    assert_eq!(macos_pressure_level(1), Some(MemoryPressureLevel::Nominal));
}
