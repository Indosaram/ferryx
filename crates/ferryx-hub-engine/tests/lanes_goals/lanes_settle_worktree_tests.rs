    use std::sync::Arc;

    use ferryx_hub_engine::lanes::settle_worktree::remote_worktree_reasons;
    use ferryx_hub_engine::paired_lane::{fake::FakeHost, scoped};

    const TREE: &str = "/srv/app/.ferryx-worktrees/ws/lane-1";

    #[tokio::test]
    async fn a_paired_lanes_worktree_is_checked_with_git_on_its_host() {
        let host = Arc::new(FakeHost::default());
        host.answer("git status --porcelain --untracked-files=no", 0, "");
        host.answer("git rev-parse --verify -q HEAD", 0, "abc\n");
        host.answer("git rev-list --count HEAD --not --remotes", 0, "0\n");
        assert!(scoped(host.clone(), remote_worktree_reasons("far", TREE))
            .await
            .is_empty());
        assert!(host
            .calls()
            .iter()
            .all(|call| call.starts_with(&format!("run far {TREE} git "))));

        host.answer(
            "git status --porcelain --untracked-files=no",
            0,
            " M src/lib.rs\n",
        );
        host.answer("git rev-list --count HEAD --not --remotes", 0, "2\n");
        let reasons = scoped(host.clone(), remote_worktree_reasons("far", TREE)).await;
        assert_eq!(
            reasons,
            vec![
                format!("uncommitted {TREE} on host far"),
                format!("unpushed {TREE} on host far (2 commit(s))"),
            ]
        );

        // An offline host, or a hub with no transport, is never a clean tree.
        host.set_offline("far", Some("relay down"));
        let offline = scoped(host, remote_worktree_reasons("far", TREE)).await;
        assert!(
            offline[0].starts_with("git state unreadable"),
            "{offline:?}"
        );
        assert!(remote_worktree_reasons("far", TREE).await[0].starts_with("git state unreadable"));
    }
