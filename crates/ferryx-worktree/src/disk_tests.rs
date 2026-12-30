use super::disk::*;
use super::{git, WorktreeManager};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::TempDir;

#[test]
fn disk_scan_counts_nested_and_hidden_files() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("nested/empty")).unwrap();
    fs::write(dir.path().join(".hidden"), b"abc").unwrap();
    fs::write(dir.path().join("nested/data"), b"12345").unwrap();
    let mut progress = Vec::new();
    let result = scan_path(dir.path(), &[], &AtomicBool::new(false), |p| {
        progress.push(p);
        Ok(())
    })
    .unwrap();
    assert_eq!(result.bytes, 8);
    assert_eq!(result.files, 2);
    assert_eq!(progress.last().unwrap(), &result);
}

#[test]
fn disk_scan_cancellation_stops_at_the_next_entry() {
    let dir = TempDir::new().unwrap();
    for n in 0..20 {
        fs::write(dir.path().join(n.to_string()), b"data").unwrap();
    }
    let cancelled = AtomicBool::new(false);
    let mut calls = 0;
    let error = scan_path(dir.path(), &[], &cancelled, |_| {
        calls += 1;
        cancelled.store(true, Ordering::Release);
        Ok(())
    })
    .unwrap_err();
    assert_eq!(
        error.code,
        ferryx_foundation::ipc_error::IpcErrorCode::ScanCancelled
    );
    assert_eq!(calls, 1);
    let complete = scan_path(dir.path(), &[], &AtomicBool::new(false), |_| Ok(())).unwrap();
    assert_eq!(complete.bytes, 80);
    assert_eq!(complete.files, 20);
}

#[test]
fn disk_scan_excludes_nested_worktree_roots() {
    let dir = TempDir::new().unwrap();
    let nested = dir.path().join("child");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("payload"), b"excluded").unwrap();
    fs::write(dir.path().join("payload"), b"own").unwrap();
    let result = scan_path(dir.path(), &[nested], &AtomicBool::new(false), |_| Ok(())).unwrap();
    assert_eq!(result.bytes, 3);
}

#[test]
fn disk_scan_missing_root_is_an_error_not_a_zero_size() {
    let dir = TempDir::new().unwrap();
    let error = scan_path(
        &dir.path().join("missing"),
        &[],
        &AtomicBool::new(false),
        |_| Ok(()),
    )
    .unwrap_err();
    assert_eq!(
        error.code,
        ferryx_foundation::ipc_error::IpcErrorCode::IoError
    );
    assert!(error.details.is_some());
}

#[cfg(unix)]
#[test]
fn disk_scan_does_not_follow_looping_or_external_symlinks() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    fs::write(dir.path().join("payload"), b"abc").unwrap();
    fs::write(outside.path().join("payload"), b"excluded").unwrap();
    std::os::unix::fs::symlink(dir.path(), dir.path().join("loop")).unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("external")).unwrap();
    let result = scan_path(dir.path(), &[], &AtomicBool::new(false), |_| Ok(())).unwrap();
    assert_eq!(result.bytes, 3);
    assert_eq!(result.files, 1);
}

fn repository() -> (TempDir, WorktreeManager) {
    let dir = TempDir::new().unwrap();
    git::run_git(dir.path(), &["init"]).unwrap();
    git::run_git(dir.path(), &["config", "user.name", "Disk Test"]).unwrap();
    git::run_git(dir.path(), &["config", "user.email", "disk@example.test"]).unwrap();
    fs::write(dir.path().join("tracked"), b"tracked").unwrap();
    git::run_git(dir.path(), &["add", "tracked"]).unwrap();
    // Fixed commit metadata, not a timing-dependent age assertion.
    let output = ferryx_foundation::util::no_window_command("git")
        .current_dir(dir.path())
        .args(["commit", "-m", "fixture"])
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let manager = WorktreeManager::new(dir.path());
    (dir, manager)
}

#[test]
fn disk_scan_merges_dirty_locked_prunable_and_detached_metadata() {
    let (_dir, manager) = repository();
    let locked = manager.worktree_path_for("ws", "locked").unwrap();
    let missing = manager.worktree_path_for("ws", "missing").unwrap();
    let detached = manager.repo_root().join("detached");
    for (slug, path) in [("locked", &locked), ("missing", &missing)] {
        manager
            .create_worktree(super::CreateWorktreeOptions::new("ws", slug, path))
            .unwrap();
    }
    // Fixture temp paths are verbatim (`\\?\C:\...`) on Windows and git rejects them as
    // arguments ("could not create leading directories of '//?/C:/...'"). Production callers
    // normalize through this helper before handing a path to git, so the fixture does too.
    let locked_arg = git::normalize_path_for_git(&locked);
    git::run_git(
        manager.repo_root(),
        &["worktree", "lock", locked_arg.to_str().unwrap()],
    )
    .unwrap();
    let detached_arg = git::normalize_path_for_git(&detached);
    git::run_git(
        manager.repo_root(),
        &[
            "worktree",
            "add",
            "--detach",
            detached_arg.to_str().unwrap(),
        ],
    )
    .unwrap();
    fs::write(locked.join("scratch"), b"dirty").unwrap();
    fs::remove_dir_all(&missing).unwrap();
    let rows = collect_workspace(&manager, &AtomicBool::new(false), |_| Ok(())).unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows
        .iter()
        .all(|row| row.last_commit_at == Some(1700000000)));
    let locked_row = rows.iter().find(|row| row.worktree.path == locked).unwrap();
    assert!(locked_row.worktree.locked.is_some());
    assert_eq!(locked_row.is_dirty, Some(true));
    assert!(locked_row
        .dirty_files
        .iter()
        .any(|file| file.path == "scratch"));
    assert!(locked_row.size_bytes.unwrap() >= 12);
    let missing_row = rows
        .iter()
        .find(|row| row.worktree.path == missing)
        .unwrap();
    assert!(missing_row.worktree.prunable.is_some());
    assert_eq!(missing_row.size_bytes, None);
    assert_eq!(missing_row.is_dirty, None);
    assert_eq!(
        missing_row.error.as_ref().unwrap().code,
        ferryx_foundation::ipc_error::IpcErrorCode::IoError
    );
    let detached_row = rows.iter().find(|row| row.worktree.detached).unwrap();
    assert_eq!(detached_row.is_dirty, Some(false));
}

#[test]
fn disk_scan_plain_folder_has_no_worktrees() {
    let dir = TempDir::new().unwrap();
    let manager = WorktreeManager::new(dir.path());
    assert!(
        collect_workspace(&manager, &AtomicBool::new(false), |_| Ok(()))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn disk_scan_parallel_collect_preserves_order_detached_batch_and_cancellation() {
    let (_dir, manager) = repository();
    let mut created_paths = Vec::new();
    for i in 0..5 {
        let wt = manager.repo_root().join(format!("detached-{i}"));
        let wt_arg = git::normalize_path_for_git(&wt);
        git::run_git(
            manager.repo_root(),
            &["worktree", "add", "--detach", wt_arg.to_str().unwrap()],
        )
        .unwrap();
        fs::write(wt.join("payload.bin"), vec![b'x'; (i + 1) * 100]).unwrap();
        created_paths.push(wt);
    }

    let mut progress_updates = 0usize;
    let rows = collect_workspace(&manager, &AtomicBool::new(false), |_| {
        progress_updates += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(rows.len(), 6);
    assert!(progress_updates >= 1);
    for row in &rows {
        assert_eq!(row.last_commit_at, Some(1700000000));
        assert!(row.size_bytes.is_some());
    }
    // Verify each detached worktree is dirty and its payload is counted without double-counting
    // sibling worktrees.
    for (i, wt_path) in created_paths.iter().enumerate() {
        let row = rows
            .iter()
            .find(|r| r.worktree.path == *wt_path)
            .expect("detached row present");
        assert_eq!(row.is_dirty, Some(true));
        assert!(row.size_bytes.unwrap() >= ((i + 1) * 100) as u64);
    }

    // Cancellation stops cleanly with ScanCancelled.
    let cancelled = AtomicBool::new(true);
    let err = collect_workspace(&manager, &cancelled, |_| Ok(())).unwrap_err();
    assert_eq!(
        err.code,
        ferryx_foundation::ipc_error::IpcErrorCode::ScanCancelled
    );
}

#[test]
fn disk_scan_many_excluded_roots_hashset_accuracy() {
    let dir = TempDir::new().unwrap();
    let mut excluded = Vec::new();
    for i in 0..100 {
        let sub = dir.path().join(format!("wt-{i:03}"));
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("ignored.txt"), b"should-not-count").unwrap();
        excluded.push(sub);
    }
    for i in 0..50 {
        fs::write(dir.path().join(format!("own-{i:03}.txt")), b"1234").unwrap();
    }
    let result = scan_path(dir.path(), &excluded, &AtomicBool::new(false), |_| Ok(())).unwrap();
    assert_eq!(result.files, 50);
    assert_eq!(result.bytes, 200);
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_disk_collect_and_excluded_roots() {
    let (_dir, manager) = repository();
    for i in 0..8 {
        let wt = manager.repo_root().join(format!("bench-wt-{i}"));
        let wt_arg = git::normalize_path_for_git(&wt);
        git::run_git(
            manager.repo_root(),
            &["worktree", "add", "--detach", wt_arg.to_str().unwrap()],
        )
        .unwrap();
        for f in 0..250 {
            fs::write(wt.join(format!("file-{f:03}.txt")), b"benchmark-payload").unwrap();
        }
    }

    let t0 = std::time::Instant::now();
    let rows = collect_workspace(&manager, &AtomicBool::new(false), |_| Ok(())).unwrap();
    let collect_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(rows.len(), 9);

    println!(
        "10WH_BENCH worktree_disk worktrees={} collect_ms={collect_ms:.2}",
        rows.len()
    );
}
