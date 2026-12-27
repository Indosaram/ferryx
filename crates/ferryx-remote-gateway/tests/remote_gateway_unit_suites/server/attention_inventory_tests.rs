use super::*;

#[test]
fn remote_attention_inventory_keeps_other_projects_and_unseen_done() {
    let selection: RemoteActiveDesktopSelection = serde_json::from_value(serde_json::json!({
        "workspaceId": "active", "worktreeLabel": "main",
        "attentionInventory": [
            { "workspaceId": "parked", "worktreeSlug": null, "worktreeLabel": "main", "state": "done" }
        ]
    })).unwrap();
    assert_eq!(
        compute_worktree_attention("parked", None, Some("main"), Some(&selection)).as_deref(),
        Some("done")
    );
    assert_eq!(
        compute_attention_rollup(["working", "done"]).as_deref(),
        Some("done")
    );
    assert_eq!(
        compute_attention_rollup(["working", " Blocked ", "done"]).as_deref(),
        Some("waiting")
    );
    assert_eq!(compute_attention_rollup(["idle", "unknown"]), None);
}
