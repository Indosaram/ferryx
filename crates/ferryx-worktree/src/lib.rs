pub mod attribution;
pub mod change_events;
pub mod checkpoint;
pub mod custody;
pub mod disk;
pub mod external_config;
pub mod git;
pub mod github_issue;
pub mod hydrate;
pub mod ipc_project;
pub mod ipc_worktree;
pub mod manager;
pub mod model;
pub use ferryx_foundation::worktree_naming as naming;
pub mod registry;
pub mod rescan;
pub mod temp_index;
pub mod worktree_custody;
pub mod worktree_disk;

#[cfg(test)]
mod disk_tests;

pub use git::*;
pub use manager::*;
pub use model::*;
pub use registry::*;
pub use rescan::*;

/// Dedicated internal workspace ID for Ferryx's Browser-mode agent chat sessions.
///
/// Uses a dot-prefixed namespace (`app.`) that `derive_workspace_id` never produces (dots are
/// normalized to hyphens) while remaining valid under `WorkspaceRegistry::validate_workspace_id`
/// and filename-safe across macOS, Linux, and Windows.
pub const BROWSER_SESSION_WORKSPACE_ID: &str = "app.ferryx-browser";

/// Returns true when `workspace_id` is an app-managed internal workspace (such as Browser-mode
/// chat) that must remain isolated from user coding project catalogs.
#[must_use]
pub fn is_internal_workspace_id(workspace_id: &str) -> bool {
    workspace_id == BROWSER_SESSION_WORKSPACE_ID
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use crate::{git, WorktreeManager};
    use std::fs;
    use tempfile::TempDir;

    pub fn setup_test_repo() -> (TempDir, WorktreeManager) {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let repo_path = temp_dir.path();
        git::run_git(repo_path, &["init"]).expect("git init failed");
        git::run_git(repo_path, &["config", "user.name", "Orca Test"])
            .expect("git config user.name failed");
        git::run_git(repo_path, &["config", "user.email", "test@orca.dev"])
            .expect("git config user.email failed");
        fs::write(repo_path.join("README.md"), "# Test Repo\n").expect("write README");
        git::run_git(repo_path, &["add", "README.md"]).expect("git add failed");
        git::run_git(repo_path, &["commit", "-m", "Initial commit"]).expect("git commit failed");
        // An isolated settings file keeps the user's worktree settings out of the tests.
        let settings = repo_path
            .join(".git")
            .join("ferryx-test-worktree-settings.json");
        let manager = WorktreeManager::new(repo_path).with_settings_path(Some(settings));
        (temp_dir, manager)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    pub use crate::test_support::setup_test_repo;
    use std::fs;
    use tempfile::TempDir;

    fn path_for(manager: &WorktreeManager, name: &str) -> std::path::PathBuf {
        manager.repo_root().join(format!("wt-{name}"))
    }

    #[test]
    fn plain_folder_without_git_registers_and_guards_worktrees() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let folder = temp_dir.path();
        fs::create_dir_all(folder.join("nested")).expect("mkdir failed");

        let manager = WorktreeManager::try_new(folder).expect("plain folder registers");
        assert_eq!(manager.repo_root(), fs::canonicalize(folder).unwrap());
        assert!(!manager.is_git_backed());

        // Worktree inspection is empty; mutations are rejected with a clear error.
        assert!(manager.list_worktrees().unwrap().is_empty());
        let err = manager
            .create_worktree(CreateWorktreeOptions::new(
                "ws-1",
                "task",
                folder.join("wt-task"),
            ))
            .unwrap_err();
        assert!(matches!(err, WorktreeError::NotAGitRepository { .. }));
    }

    fn init_repo_with_commit(path: &std::path::Path) {
        git::run_git(path, &["init"]).expect("git init failed");
        git::run_git(path, &["config", "user.name", "Orca Test"]).expect("git config failed");
        git::run_git(path, &["config", "user.email", "test@orca.dev"]).expect("git config failed");
        fs::write(path.join("README.md"), "# Later\n").expect("write README");
        git::run_git(path, &["add", "README.md"]).expect("git add failed");
        git::run_git(path, &["commit", "-m", "Initial commit"]).expect("git commit failed");
    }

    #[test]
    fn registered_plain_folder_follows_a_later_git_init_and_removal() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let folder = temp_dir.path();
        let registry = WorkspaceRegistry::new();
        registry
            .register("later", folder)
            .expect("plain folder registers");
        assert!(!registry.manager("later").unwrap().is_git_backed());

        init_repo_with_commit(folder);
        // Registering the same root again keeps the cached manager, which must
        // still see the repository instead of the plain folder it first saw.
        registry.register("later", folder).expect("re-register");
        let manager = registry.manager("later").unwrap();
        assert!(manager.is_git_backed());
        let listed = manager.list_worktrees().expect("list after git init");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, fs::canonicalize(folder).unwrap());

        fs::remove_dir_all(folder.join(".git")).expect("remove .git");
        let manager = registry.manager("later").unwrap();
        assert!(!manager.is_git_backed());
        assert!(manager.list_worktrees().unwrap().is_empty());
    }

    #[test]
    fn plain_folder_stays_plain_when_a_parent_folder_becomes_a_repository() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let child = temp_dir.path().join("child");
        fs::create_dir_all(&child).expect("mkdir failed");
        let manager = WorktreeManager::try_new(&child).expect("plain folder registers");

        init_repo_with_commit(temp_dir.path());
        assert!(
            !manager.is_git_backed(),
            "a parent repository must not widen the child's root jail"
        );
        assert!(manager.list_worktrees().unwrap().is_empty());
    }

    #[test]
    fn branch_namespace_formatting_and_validation() {
        assert_eq!(
            WorktreeManager::format_branch_name("ws-123", "task-a").unwrap(),
            "ferryx/ws-123/task-a"
        );
        assert_eq!(
            WorktreeManager::format_branch_name("session_1", "feature/subtask").unwrap(),
            "ferryx/session_1/feature/subtask"
        );
        assert!(WorktreeManager::format_branch_name("", "slug").is_err());
        assert!(WorktreeManager::format_branch_name("ws", "").is_err());
        assert!(WorktreeManager::format_branch_name("ws..1", "slug").is_err());
        assert!(WorktreeManager::format_branch_name("ws", "slug with space").is_err());
        assert!(WorktreeManager::format_branch_name("ws", "slug:name").is_err());
        assert!(WorktreeManager::format_branch_name("ws", "slug~1").is_err());
        assert!(WorktreeManager::format_branch_name("ws", "slug.lock").is_err());
        assert!(WorktreeManager::format_branch_name("ws/extra", "slug").is_err());
        assert!(WorktreeManager::format_branch_name("ws", "nested/-slug").is_err());

        let info = WorktreeManager::parse_branch_name("refs/heads/ferryx/ws-abc/my-task").unwrap();
        assert_eq!(info.ws_id, "ws-abc");
        assert_eq!(info.slug, "my-task");
        // Legacy input: Orca-era branches still parse.
        let legacy = WorktreeManager::parse_branch_name("refs/heads/orca/ws-abc/my-task").unwrap();
        assert_eq!(legacy.ws_id, "ws-abc");
        assert_eq!(legacy.slug, "my-task");
        assert!(WorktreeManager::parse_branch_name("refs/heads/main").is_none());
    }

    const LEGACY_DIR: &str = naming::LEGACY_WORKTREE_DIRS[0];
    const LEGACY_PREFIX: &str = naming::LEGACY_BRANCH_PREFIXES[0];

    /// Creates an Orca-era managed worktree the way older builds did: `.orca-worktrees/<ws>/<slug>`
    /// on branch `orca/<ws>/<slug>`, without going through the manager.
    fn create_legacy_orca_worktree(
        manager: &WorktreeManager,
        ws: &str,
        slug: &str,
    ) -> std::path::PathBuf {
        let path = manager.repo_root().join(LEGACY_DIR).join(ws).join(slug);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // git rejects Windows verbatim (`\\?\`) paths that come from the canonicalized repo root.
        let path_arg = git::strip_verbatim_prefix(path.to_str().unwrap());
        git::run_git(
            manager.repo_root(),
            &[
                "worktree",
                "add",
                "-b",
                &format!("{LEGACY_PREFIX}/{ws}/{slug}"),
                &path_arg,
            ],
        )
        .unwrap();
        fs::canonicalize(path).unwrap()
    }

    #[test]
    fn a_new_worktree_uses_the_ferryx_names() {
        let (_temp, manager) = setup_test_repo();
        let path = manager.worktree_path_for("ws1", "b").unwrap();
        assert_eq!(path, manager.repo_root().join(".ferryx-worktrees/ws1/b"));
        let created = manager
            .create_worktree(CreateWorktreeOptions::new("ws1", "b", &path))
            .unwrap();
        assert_eq!(created.branch_short_name(), Some("ferryx/ws1/b"));
        assert!(!manager.repo_root().join(LEGACY_DIR).exists());
        let found = manager.find_worktree_by_slug("ws1", "b").unwrap().unwrap();
        assert_eq!(found.path, created.path);
    }

    #[test]
    fn a_legacy_orca_worktree_is_still_managed() {
        let (_temp, manager) = setup_test_repo();
        let registry = WorkspaceRegistry::new();
        registry
            .register("workspace-legacy", manager.repo_root())
            .unwrap();
        let legacy = create_legacy_orca_worktree(&manager, "ws1", "a");
        let identity = WorktreeIdentity {
            ws_id: "ws1".into(),
            slug: "a".into(),
        };

        // Resolution, lookup and identity parsing all recognize the legacy layout.
        assert_eq!(manager.worktree_path_for("ws1", "a").unwrap(), legacy);
        let found = manager.find_worktree_by_slug("ws1", "a").unwrap().unwrap();
        assert_eq!(found.path, legacy);
        assert_eq!(found.orca_info().unwrap().slug, "a");
        let (_, resolved) = registry
            .resolve_worktree("workspace-legacy", &identity)
            .unwrap();
        assert_eq!(resolved.path, legacy);

        // A new worktree in the same repo keeps the repo's legacy layout (no mixed layouts).
        let next = manager.worktree_path_for("ws1", "b").unwrap();
        let created = manager
            .create_worktree(CreateWorktreeOptions::new("ws1", "b", &next))
            .unwrap();
        assert_eq!(
            created.branch_short_name(),
            Some(format!("{LEGACY_PREFIX}/ws1/b").as_str())
        );

        // Both are listed, and deleting the legacy one deletes its legacy branch.
        assert_eq!(manager.list_worktrees().unwrap().len(), 3);
        manager.delete_worktree_and_branch(&legacy, true).unwrap();
        assert!(!legacy.exists());
        let branches = git::run_git(manager.repo_root(), &["branch", "--list"]).unwrap();
        assert!(!branches.contains(&format!("{LEGACY_PREFIX}/ws1/a")));
    }

    #[test]
    fn a_repo_with_legacy_worktrees_keeps_the_legacy_names_by_default() {
        let (_temp, manager) = setup_test_repo();
        assert_eq!(manager.layout().branch_prefix, "ferryx");
        assert_eq!(manager.layout().worktree_dir, ".ferryx-worktrees");
        create_legacy_orca_worktree(&manager, "ws1", "a");
        let layout = manager.layout();
        assert_eq!(layout.branch_prefix, LEGACY_PREFIX);
        assert_eq!(layout.worktree_dir, LEGACY_DIR);
        assert_eq!(
            manager.worktree_path_for("ws1", "b").unwrap(),
            manager.repo_root().join(LEGACY_DIR).join("ws1/b")
        );
        // Choosing a prefix explicitly moves new worktrees to the Ferryx dir; the legacy
        // worktree stays where it is and is still found.
        naming::write_configured_prefix(
            manager.settings_path().unwrap(),
            manager.repo_root(),
            Some("ferryx"),
        )
        .unwrap();
        assert_eq!(manager.layout().worktree_dir, ".ferryx-worktrees");
        assert!(manager.find_worktree_by_slug("ws1", "a").unwrap().is_some());
    }

    #[test]
    fn a_custom_prefix_is_used_and_validated() {
        let (_temp, manager) = setup_test_repo();
        assert!(matches!(
            WorktreeManager::format_branch_name_with_prefix("Bad Prefix!", "ws", "slug", false),
            Err(WorktreeError::InvalidNamespace { .. })
        ));
        assert!(naming::validate_branch_prefix("Bad Prefix!").is_err());

        naming::write_configured_prefix(
            manager.settings_path().unwrap(),
            manager.repo_root(),
            Some("team"),
        )
        .unwrap();
        let path = manager.worktree_path_for("ws1", "c").unwrap();
        assert_eq!(path, manager.repo_root().join(".ferryx-worktrees/ws1/c"));
        let created = manager
            .create_worktree(CreateWorktreeOptions::new("ws1", "c", &path))
            .unwrap();
        assert_eq!(created.branch_short_name(), Some("team/ws1/c"));
        // The custom prefix is a known managed prefix: the worktree is found and owned.
        let found = manager.find_worktree_by_slug("ws1", "c").unwrap().unwrap();
        assert_eq!(found.path, created.path);
        assert_eq!(
            manager.parse_managed_branch("team/ws1/c"),
            Some(OrcaWorktreeInfo {
                ws_id: "ws1".into(),
                slug: "c".into()
            })
        );
        assert!(manager.is_identity_branch(Some("team/ws1/c"), "ws1", "c"));
        // Clearing the setting restores the default for new worktrees.
        naming::write_configured_prefix(
            manager.settings_path().unwrap(),
            manager.repo_root(),
            None,
        )
        .unwrap();
        assert_eq!(manager.layout().branch_prefix, "ferryx");
    }

    #[test]
    fn parse_worktree_list_porcelain() {
        let sample = r#"worktree /Users/orca/code/main
HEAD 0123456789abcdef0123456789abcdef01234567
branch refs/heads/master

worktree /Users/orca/code/wt-1
HEAD 1123456789abcdef0123456789abcdef01234567
branch refs/heads/orca/ws-1/task-1

worktree /Users/orca/code/wt-locked
HEAD 2123456789abcdef0123456789abcdef01234567
branch refs/heads/orca/ws-1/locked-task
locked maintenance in progress

worktree /Users/orca/code/wt-detached
HEAD 3123456789abcdef0123456789abcdef01234567
detached

worktree /Users/orca/code/wt-prunable
HEAD 4123456789abcdef0123456789abcdef01234567
prunable reason gitdir gone
"#;
        let worktrees = git::parse_worktree_list_porcelain(sample).expect("parse failed");
        assert_eq!(worktrees.len(), 5);
        assert_eq!(
            worktrees[1].branch_short_name(),
            Some(format!("{LEGACY_PREFIX}/ws-1/task-1").as_str())
        );
        // Legacy input: an Orca branch still yields its managed identity.
        assert_eq!(
            worktrees[1].orca_info(),
            Some(OrcaWorktreeInfo {
                ws_id: "ws-1".into(),
                slug: "task-1".into()
            })
        );
        assert_eq!(
            worktrees[2].locked.as_deref(),
            Some("maintenance in progress")
        );
        assert!(worktrees[3].detached);
        assert_eq!(worktrees[4].prunable.as_deref(), Some("reason gitdir gone"));
    }

    #[test]
    fn parse_status_porcelain_v1_and_v2() {
        let clean = git::parse_status_porcelain("");
        assert!(!clean.is_dirty);

        let v1 = git::parse_status_porcelain(" M src/lib.rs\n?? new_file.txt\nD  deleted.rs\n");
        assert!(v1.is_dirty);
        assert_eq!(v1.files.len(), 3);
        assert_eq!(v1.files[0].path, "src/lib.rs");

        let v2 = git::parse_status_porcelain(
            "1 .M N... 100644 100644 100644 123 123 src/main.rs\n? untracked.json\n",
        );
        assert!(v2.is_dirty);
        assert_eq!(v2.files.len(), 2);
        assert_eq!(v2.files[0].status_code, ".M");
    }

    #[test]
    fn create_find_and_list_worktree() {
        let (_temp, manager) = setup_test_repo();
        let path = manager.worktree_path_for("ws-alpha", "feat-login").unwrap();
        let created = manager
            .create_worktree(CreateWorktreeOptions::new("ws-alpha", "feat-login", &path))
            .expect("create worktree");
        assert_eq!(
            created.branch_short_name(),
            Some("ferryx/ws-alpha/feat-login")
        );
        assert!(path.join("README.md").exists());
        assert_eq!(manager.list_worktrees().unwrap().len(), 2);
        assert!(manager.find_worktree(&path).unwrap().is_some());
        assert!(manager
            .find_worktree_by_slug("ws-alpha", "feat-login")
            .unwrap()
            .is_some());
        assert!(!manager.is_dirty(&path).unwrap());
    }

    #[test]
    fn safe_delete_clean_worktree() {
        let (_temp, manager) = setup_test_repo();
        let path = path_for(&manager, "clean");
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-safe", "task-clean", &path))
            .unwrap();
        manager.safe_delete(&path).expect("safe delete");
        assert!(!path.exists());
        assert_eq!(manager.list_worktrees().unwrap().len(), 1);
    }

    #[test]
    fn dirty_worktree_survives_force_remove_but_yields_to_explicit_destructive_delete() {
        let (_temp, manager) = setup_test_repo();
        let path = path_for(&manager, "dirty");
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-dirty", "task-dirty", &path))
            .unwrap();
        let scratch = path.join("scratchpad.txt");
        fs::write(&scratch, "temporary notes").unwrap();
        assert!(manager.is_dirty(&path).unwrap());
        assert!(matches!(
            manager.safe_delete(&path),
            Err(WorktreeError::DirtyWorktree { .. })
        ));
        assert!(matches!(
            manager.remove_worktree(&path, true),
            Err(WorktreeError::DirtyWorktree { .. })
        ));
        assert!(scratch.exists());

        // Destructive deletion explicitly removes dirty worktrees and deletes the branch.
        manager
            .delete_worktree_and_branch_destructive(&path, true)
            .expect("destructive deletion removes dirty worktree");
        assert!(!path.exists());
        let branches = git::run_git(manager.repo_root(), &["branch", "--list"]).unwrap();
        assert!(!branches.contains("ferryx/ws-dirty/task-dirty"));
    }

    #[test]
    fn safe_branch_delete_removes_merged_branch() {
        let (_temp, manager) = setup_test_repo();
        let path = path_for(&manager, "branch-delete");
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-branch", "task-del", &path))
            .unwrap();
        manager
            .delete_worktree_and_branch(&path, true)
            .expect("delete merged branch");
        assert!(!path.exists());
        let branches = git::run_git(manager.repo_root(), &["branch", "--list"]).unwrap();
        assert!(!branches.contains("ferryx/ws-branch/task-del"));
    }

    #[test]
    fn leftover_branch_is_reported_as_branch_already_exists() {
        let (_temp, manager) = setup_test_repo();
        let branch = manager.branch_name_for("ws", "kept").unwrap();
        git::run_git(manager.repo_root(), &["branch", &branch]).unwrap();
        let target = path_for(&manager, "kept");
        let err = manager
            .create_worktree(CreateWorktreeOptions::new("ws", "kept", &target))
            .unwrap_err();
        assert!(
            matches!(&err, WorktreeError::BranchAlreadyExists { branch: b } if *b == branch),
            "{err:?}"
        );
        assert!(!target.exists());
        assert_eq!(
            ferryx_foundation::ipc_error::IpcError::from(err).code,
            ferryx_foundation::ipc_error::IpcErrorCode::WorktreeAlreadyExists
        );
    }

    #[test]
    fn existing_target_and_missing_status_are_rejected() {
        let (_temp, manager) = setup_test_repo();
        let existing = path_for(&manager, "existing");
        fs::create_dir_all(&existing).unwrap();
        assert!(matches!(
            manager.create_worktree(CreateWorktreeOptions::new("ws", "existing", &existing)),
            Err(WorktreeError::WorktreeAlreadyExists { .. })
        ));

        let missing = path_for(&manager, "missing");
        assert!(matches!(
            manager.check_dirty(&missing),
            Err(WorktreeError::WorktreeNotFound { .. })
        ));
    }

    #[test]
    fn multiple_worktrees_remain_isolated() {
        let (_temp, manager) = setup_test_repo();
        let wt1 = path_for(&manager, "one");
        let wt2 = path_for(&manager, "two");
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-1", "worker-1", &wt1))
            .unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-2", "worker-2", &wt2))
            .unwrap();
        fs::write(wt1.join("worker1.log"), "working").unwrap();
        assert!(manager.is_dirty(&wt1).unwrap());
        assert!(!manager.is_dirty(&wt2).unwrap());
        assert!(manager.safe_delete(&wt1).is_err());
        assert!(manager.safe_delete(&wt2).is_ok());
    }

    #[test]
    fn registry_resolves_only_registered_workspace_identity() {
        let (_temp, manager) = setup_test_repo();
        let registry = WorkspaceRegistry::new();
        registry
            .register("workspace-a", manager.repo_root())
            .unwrap();
        let identity = WorktreeIdentity {
            ws_id: "ws".into(),
            slug: "task".into(),
        };
        let target = registry.target_path("workspace-a", &identity).unwrap();
        assert!(target.starts_with(manager.repo_root()));
        assert!(matches!(
            registry.manager("missing"),
            Err(WorktreeError::WorkspaceNotFound { .. })
        ));
    }

    #[test]
    fn worktree_manager_keeps_nested_subdirectory_as_plain_folder() {
        let (_temp, manager) = setup_test_repo();
        let nested_directory = manager.repo_root().join("src-tauri");
        fs::create_dir_all(&nested_directory).expect("create nested directory");
        let canonical_nested = fs::canonicalize(&nested_directory).unwrap();

        let resolved = WorktreeManager::try_new(&nested_directory)
            .expect("nested subdirectory inside a Git repo must register as a plain folder");

        assert_eq!(resolved.repo_root(), canonical_nested);
        assert!(
            !resolved.is_git_backed(),
            "a subdirectory without its own .git must not inherit the parent repository"
        );
        assert!(resolved.list_worktrees().unwrap().is_empty());

        // Initializing Git directly inside the nested directory promotes it independently.
        init_repo_with_commit(&nested_directory);
        assert!(resolved.is_git_backed());
        assert_eq!(resolved.list_worktrees().unwrap().len(), 1);
    }

    #[test]
    fn git_merge_base_is_ancestor_and_branch_merge_detection() {
        let (_temp, manager) = setup_test_repo();
        let wt_path = manager.worktree_path_for("ws-merge", "task-merge").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new(
                "ws-merge",
                "task-merge",
                &wt_path,
            ))
            .expect("create worktree");

        // Newly branched from HEAD is an ancestor of HEAD
        let branch = "ferryx/ws-merge/task-merge";
        assert!(git::git_merge_base_is_ancestor(manager.repo_root(), branch, "HEAD").unwrap());
        assert!(manager.branch_is_merged(branch).unwrap());

        // Add a commit to the worktree branch -> no longer an ancestor of HEAD
        fs::write(wt_path.join("new_feature.txt"), "feature data").unwrap();
        git::run_git(&wt_path, &["add", "new_feature.txt"]).unwrap();
        git::run_git(&wt_path, &["commit", "-m", "add feature"]).unwrap();

        assert!(!git::git_merge_base_is_ancestor(manager.repo_root(), branch, "HEAD").unwrap());
        assert!(!manager.branch_is_merged(branch).unwrap());

        // Merge the branch into HEAD (main/master) -> becomes an ancestor of HEAD again
        git::run_git(manager.repo_root(), &["merge", branch]).unwrap();
        assert!(git::git_merge_base_is_ancestor(manager.repo_root(), branch, "HEAD").unwrap());
        assert!(manager.branch_is_merged(branch).unwrap());
    }

    #[test]
    fn resolve_worktree_by_path_and_identity() {
        let (_temp, manager) = setup_test_repo();
        let registry = WorkspaceRegistry::new();
        registry
            .register("workspace-test", manager.repo_root())
            .unwrap();

        let identity = WorktreeIdentity {
            ws_id: "ws-direct".into(),
            slug: "direct-task".into(),
        };

        // Before creation, resolve fails with WorktreeIdentityNotFound
        assert!(matches!(
            registry.resolve_worktree("workspace-test", &identity),
            Err(WorktreeError::WorktreeIdentityNotFound { .. })
        ));

        let wt_path = manager
            .worktree_path_for(&identity.ws_id, &identity.slug)
            .unwrap();
        let created = manager
            .create_worktree(CreateWorktreeOptions::new(
                &identity.ws_id,
                &identity.slug,
                &wt_path,
            ))
            .expect("create worktree");
        assert_eq!(
            created.branch_short_name(),
            Some("ferryx/ws-direct/direct-task")
        );

        // After creation, resolve succeeds and returns matching canonical path
        let (resolved_mgr, resolved_wt) = registry
            .resolve_worktree("workspace-test", &identity)
            .expect("resolve worktree");
        assert_eq!(resolved_wt.path, created.path);
        assert_eq!(resolved_mgr.repo_root(), manager.repo_root());
    }

    #[test]
    fn external_worktrees_lists_only_live_checkouts_outside_the_root() {
        let (_temp, manager) = setup_test_repo();
        let inside = manager.worktree_path_for("ws-in", "inside").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-in", "inside", &inside))
            .unwrap();

        let elsewhere = TempDir::new().unwrap();
        let orca = elsewhere
            .path()
            .join("orca")
            .join("workspaces")
            .join("lectures")
            .join("feat");
        fs::create_dir_all(orca.parent().unwrap()).unwrap();
        let plain = elsewhere.path().join("plain-checkout");
        let gone = elsewhere.path().join("gone");
        for (path, branch) in [(&orca, "orca-feat"), (&plain, "plain"), (&gone, "gone")] {
            git::run_git(
                manager.repo_root(),
                &["worktree", "add", "-b", branch, path.to_str().unwrap()],
            )
            .unwrap();
        }
        // A removed checkout is prunable in Git and must not be offered for import.
        fs::remove_dir_all(&gone).unwrap();

        let mut external = manager.list_external_worktrees().unwrap();
        external.sort_by(|a, b| a.worktree.path.cmp(&b.worktree.path));
        let paths: Vec<_> = external.iter().map(|e| e.worktree.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                fs::canonicalize(&orca).unwrap(),
                fs::canonicalize(&plain).unwrap()
            ]
        );
        assert!(external[0].created_by_orca);
        assert_eq!(external[0].worktree.branch_short_name(), Some("orca-feat"));
        assert!(!external[1].created_by_orca);

        // The in-root listing is unchanged: outside checkouts stay out until imported.
        let listed: Vec<_> = manager
            .list_worktrees()
            .unwrap()
            .into_iter()
            .map(|wt| wt.path)
            .collect();
        assert_eq!(listed.len(), 2);
        assert!(!listed.iter().any(|path| paths.contains(path)));

        // Importing one is plain project registration of its own folder.
        let imported = WorktreeManager::try_new(&external[0].worktree.path).unwrap();
        assert_eq!(imported.repo_root(), external[0].worktree.path);
    }

    #[test]
    fn external_worktrees_are_empty_for_plain_folders() {
        let temp_dir = TempDir::new().unwrap();
        let manager = WorktreeManager::try_new(temp_dir.path()).unwrap();
        assert!(manager.list_external_worktrees().unwrap().is_empty());
    }

    #[test]
    fn orca_workspace_path_detection_matches_components() {
        assert!(is_orca_workspace_path(std::path::Path::new(
            "/Users/me/orca/workspaces/lectures/feat"
        )));
        assert!(!is_orca_workspace_path(std::path::Path::new(
            "/Users/me/orca-workspaces/feat"
        )));
        assert!(!is_orca_workspace_path(std::path::Path::new(
            "/Users/me/orca/other/workspaces"
        )));
        assert!(!is_orca_workspace_path(std::path::Path::new("/srv/repo")));
    }

    #[test]
    fn worktree_manager_rejects_filesystem_root() {
        #[cfg(unix)]
        let root = std::path::Path::new("/");
        #[cfg(windows)]
        let root = std::path::Path::new("C:\\");

        assert!(matches!(
            WorktreeManager::try_new(root),
            Err(WorktreeError::InvalidRepoRoot { .. })
        ));
    }

    fn exclude_file_of(manager: &WorktreeManager) -> std::path::PathBuf {
        let common = git::run_git(manager.repo_root(), &["rev-parse", "--git-common-dir"]).unwrap();
        naming::exclude_file(manager.repo_root(), &common)
    }

    #[test]
    fn creating_a_worktree_excludes_it_from_status() {
        let (_dir, manager) = setup_test_repo();
        for slug in ["first", "second"] {
            let path = manager.worktree_path_for("ws-ex", slug).unwrap();
            manager
                .create_worktree(CreateWorktreeOptions::new("ws-ex", slug, &path))
                .unwrap();
        }
        let status = git::run_git(manager.repo_root(), &["status", "--porcelain"]).unwrap();
        assert_eq!(
            status.trim(),
            "",
            "managed worktrees leaked into git status"
        );
        assert!(
            !manager.repo_root().join(".gitignore").exists(),
            "the user's .gitignore must never be written"
        );
        let exclude = fs::read_to_string(exclude_file_of(&manager)).unwrap();
        let pattern = naming::exclude_pattern(naming::WORKTREE_DIR);
        assert_eq!(exclude.lines().filter(|line| *line == pattern).count(), 1);
    }

    #[test]
    fn exclude_is_written_once() {
        let (_dir, manager) = setup_test_repo();
        let file = exclude_file_of(&manager);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        // No trailing newline: the appended pattern must still land on its own line.
        fs::write(&file, "# user rule\n*.log").unwrap();
        fs::create_dir_all(manager.repo_root().join(naming::LEGACY_WORKTREE_DIRS[0])).unwrap();
        let patterns = naming::managed_exclude_patterns(manager.repo_root(), naming::WORKTREE_DIR);
        assert_eq!(
            patterns,
            vec![
                "/.ferryx-worktrees/".to_string(),
                "/.orca-worktrees/".to_string()
            ]
        );
        assert_eq!(naming::ensure_excluded(&file, &patterns).unwrap(), 2);
        assert_eq!(naming::ensure_excluded(&file, &patterns).unwrap(), 0);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "# user rule\n*.log\n/.ferryx-worktrees/\n/.orca-worktrees/\n"
        );
        // A bare entry the user already wrote covers the dir.
        fs::write(&file, ".ferryx-worktrees\n").unwrap();
        let current = [naming::exclude_pattern(naming::WORKTREE_DIR)];
        assert_eq!(naming::ensure_excluded(&file, &current).unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_creation_survives_an_unwritable_exclude() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, manager) = setup_test_repo();
        let info = exclude_file_of(&manager).parent().unwrap().to_path_buf();
        fs::create_dir_all(&info).unwrap();
        let _ = fs::remove_file(info.join("exclude"));
        fs::set_permissions(&info, fs::Permissions::from_mode(0o555)).unwrap();
        let path = manager.worktree_path_for("ws-ro", "task").unwrap();
        let created = manager.create_worktree(CreateWorktreeOptions::new("ws-ro", "task", &path));
        fs::set_permissions(&info, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(created.is_ok(), "{created:?}");
        // A process that is not held to file modes (root) writes the exclude anyway.
        assert_eq!(
            info.join("exclude").exists(),
            !ferryx_foundation::private_file::file_modes_are_enforced()
        );
    }
}
