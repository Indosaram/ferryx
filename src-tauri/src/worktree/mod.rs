//! Thin backend re-export of [`ferryx_worktree`] plus the desktop Tauri rescan task wiring.

pub use ferryx_worktree::*;

#[cfg(feature = "desktop")]
/// Spawns the GUI-process rescan task, which emits `worktree_changed` for
/// externally created, removed, or moved worktrees (see `rescan::run_rescan_loop`).
pub fn spawn_worktree_rescan_task<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    registry: WorkspaceRegistry,
) {
    crate::ipc::worktree::register_desktop_emitter(app.clone());
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(rescan::run_rescan_loop(
        registry,
        rescan::WORKTREE_REF_SWEEP_SPACING,
        move |changes| emit_detected_changes_to_app(&app, changes),
    )));
}

#[cfg(feature = "desktop")]
/// Hands one sweep's detected changes to the frontend as `worktree_changed`.
fn emit_detected_changes_to_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    changes: Vec<DetectedWorktreeChange>,
) {
    for change in changes {
        tracing::debug!(
            workspace_id = %change.workspace_id,
            ws_id = %change.identity.ws_id,
            slug = %change.identity.slug,
            kind = ?change.kind,
            "worktree rescan detected an external change"
        );
        if let Err(error) = crate::ipc::worktree::emit_worktree_changed(
            app,
            change.workspace_id,
            change.identity,
            change.kind,
        ) {
            tracing::warn!(error = %error, "failed to emit worktree rescan change");
        }
    }
}

#[cfg(test)]
pub mod tests {
    pub use ferryx_worktree::test_support::setup_test_repo;

    /// Task-8 QA: the frontend's `worktree_changed` listener of a running app
    /// hears about a checkout added by a plain `git worktree add` within 2s,
    /// and the worktree list IPC the sidebar refreshes with then contains it.
    /// Prints the measured latency for the evidence file.
    #[cfg(feature = "desktop")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn qa_running_app_lists_an_external_worktree_within_two_seconds() {
        use super::{emit_detected_changes_to_app, git, rescan, WorkspaceRegistry};
        use crate::ipc::worktree::{cmd_worktree_list, WORKTREE_CHANGED_EVENT};
        use std::time::{Duration, Instant};
        use tauri::{Listener as _, Manager as _};

        let (_temp, manager) = setup_test_repo();
        let registry = WorkspaceRegistry::new();
        registry.register("ws-a", manager.repo_root()).unwrap();
        let root = manager.repo_root().to_path_buf();
        let app = tauri::test::mock_builder()
            .manage(registry.clone())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (heard_tx, mut heard) = tokio::sync::mpsc::unbounded_channel();
        app.listen(WORKTREE_CHANGED_EVENT, move |event: tauri::Event| {
            let _ = heard_tx.send((Instant::now(), event.payload().to_string()));
        });
        let (swept_tx, mut swept) = tokio::sync::mpsc::unbounded_channel();
        let handle = app.handle().clone();
        // The production loop and emitter; the sweep signal only tells the
        // test when the silent baseline is in place.
        let rescan = tokio::spawn(rescan::run_rescan_loop(
            registry.clone(),
            rescan::WORKTREE_REF_SWEEP_SPACING,
            move |changes| {
                emit_detected_changes_to_app(&handle, changes);
                let _ = swept_tx.send(());
            },
        ));
        tokio::time::timeout(Duration::from_secs(30), swept.recv())
            .await
            .expect("baseline sweep")
            .unwrap();

        for slug in ["qa-external-1", "qa-external-2", "qa-external-3"] {
            let added = Instant::now();
            git::run_git(&root, &["worktree", "add", "-b", slug, slug]).unwrap();
            let git_done = added.elapsed();
            let heard_at = loop {
                let (at, payload) = tokio::time::timeout_at(
                    tokio::time::Instant::from_std(added) + Duration::from_secs(2),
                    heard.recv(),
                )
                .await
                .unwrap_or_else(|_| {
                    panic!("no worktree_changed for {slug} within 2s of git worktree add")
                })
                .unwrap();
                let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
                if payload["worktree"]["slug"] == slug && payload["kind"] == "created" {
                    assert_eq!(payload["workspaceId"], "ws-a", "{payload}");
                    break at;
                }
            };
            let listed = cmd_worktree_list(app.handle().clone(), app.state(), "ws-a".into())
                .await
                .unwrap();
            let listed_at = added.elapsed();
            assert!(
                listed.iter().any(|worktree| worktree.path.ends_with(slug)),
                "{slug} missing from the worktree list: {listed:?}"
            );
            assert!(
                listed_at < Duration::from_secs(2),
                "{slug} listed after {listed_at:?}"
            );
            println!(
                "QA-RESCAN slug={slug} git_worktree_add_ms={} event_ms={} listed_ms={} listed_count={}",
                git_done.as_millis(),
                heard_at.duration_since(added).as_millis(),
                listed_at.as_millis(),
                listed.len()
            );
        }
        rescan.abort();
    }
}
