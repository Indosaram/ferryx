    use ferryx_hub_engine::supervisor::lane_launch::*;
    use ferryx_hub_core::agent_control::LaneLaunch;
    use ferryx_hub_core::agent_control::OwnedWorktree;
    use std::path::Path;
    use serde_json::json;

    fn lane(path: &str, repo: &str, registered: bool) -> LaneLaunch {
        LaneLaunch {
            owned_worktree: Some(OwnedWorktree {
                path: path.into(),
                repo: repo.into(),
                host_id: None,
            }),
            registered_project: registered,
            model: None,
        }
    }

    #[test]
    fn only_the_hubs_own_worktree_of_a_trusted_repository_is_auto_trusted() {
        let path = "/code/app-lanes/lane-7";
        // Trusted by the agent, or registered on this host: either is the owner's trust.
        assert!(auto_trust(&lane(path, "/code/app", false), path, true).is_ok());
        assert!(auto_trust(&lane(path, "/code/app", true), path, false).is_ok());
        assert_eq!(
            auto_trust(
                &lane(path, "/code/app", true),
                "/code/app-lanes/lane-7/",
                false
            )
            .map(|tree| tree.path.clone()),
            Ok(path.to_owned())
        );
        // Neither: the owner never trusted the source.
        assert!(auto_trust(&lane(path, "/code/app", false), path, false)
            .unwrap_err()
            .contains("has not trusted /code/app"));
        // Not a hub-created worktree at all.
        assert!(auto_trust(&LaneLaunch::default(), path, true)
            .unwrap_err()
            .contains("not a worktree the hub created"));
        // The pane opened somewhere else than the recorded worktree.
        assert!(
            auto_trust(&lane(path, "/code/app", true), "/code/app", true)
                .unwrap_err()
                .contains("not in the hub's worktree")
        );
        // A recorded worktree outside the `<repo>-lanes` layout.
        for odd in [
            "/tmp/lane-7",
            "/code/other-lanes/lane-7",
            "/code/app-lanes/x/lane-7",
        ] {
            assert!(
                auto_trust(&lane(odd, "/code/app", true), odd, true).is_err(),
                "{odd}"
            );
        }
    }

    #[test]
    fn a_paired_hosts_own_worktree_is_trusted_only_for_a_project_registered_on_that_host() {
        let path = "/srv/app/.ferryx-worktrees/ws/lane-7";
        let remote = |registered: bool| LaneLaunch {
            owned_worktree: Some(OwnedWorktree {
                path: path.into(),
                repo: "/srv/app".into(),
                host_id: Some("far".into()),
            }),
            registered_project: registered,
            model: None,
        };
        // The host named the tree when it created it: its layout is not the local one.
        assert!(auto_trust(&remote(true), path, false).is_ok());
        assert!(auto_trust(&remote(false), path, false)
            .unwrap_err()
            .contains("has not trusted /srv/app"));
        assert!(auto_trust(&remote(true), "/srv/app", false)
            .unwrap_err()
            .contains("not in the hub's worktree"));
    }

    #[test]
    fn the_registered_project_must_be_the_worktrees_own_repository() {
        assert!(common_dir_is_repo("/code/app/.git", "/code/app"));
        assert!(common_dir_is_repo("/code/app/.git/", "/code/app/"));
        assert!(common_dir_is_repo(r"C:\code\app\.git", r"C:\code\app"));
        assert!(common_dir_is_repo("/srv/app.git", "/srv/app.git"));
        assert!(!common_dir_is_repo("/code/other/.git", "/code/app"));
        assert!(!common_dir_is_repo("/code/app2/.git", "/code/app"));
        assert!(!common_dir_is_repo("/.git", "/"));
        // A bare repository named like the top level is another repository.
        assert!(!common_dir_is_repo("/srv/app.git", "/srv/app"));
    }

    #[test]
    fn claudes_trust_is_read_for_the_repository_or_a_folder_above_it() {
        let config = serde_json::json!({
            "projects": {
                "/code/app": {"hasTrustDialogAccepted": true},
                "/code/half": {"hasTrustDialogAccepted": false},
                "/work": {"hasTrustDialogAccepted": true},
                "C:/Users/o/app": {"hasTrustDialogAccepted": true}
            }
        });
        assert!(claude_trusts(&config, "/code/app"));
        assert!(claude_trusts(&config, "/work/nested/repo"));
        assert!(!claude_trusts(&config, "/code/half"));
        assert!(!claude_trusts(&config, "/code/elsewhere"));
        assert!(!claude_trusts(&serde_json::json!({}), "/code/app"));
        // The worktree's own sibling path is not the repository.
        assert!(!claude_trusts(&config, "/code/app-lanes/lane-7"));
        assert_eq!(
            claude_config_path(None, Some(Path::new("/home/o"))),
            Some(Path::new("/home/o/.claude.json").to_path_buf())
        );
        assert_eq!(
            claude_config_path(Some(" /cfg "), Some(Path::new("/home/o"))),
            Some(Path::new("/cfg/.claude.json").to_path_buf())
        );
        assert_eq!(claude_config_path(Some(""), None), None);
    }

    #[cfg(windows)]
    #[test]
    fn claudes_trust_reads_forward_slash_keys_on_windows() {
        let config = serde_json::json!({
            "projects": {"C:/Users/o/app": {"hasTrustDialogAccepted": true}}
        });
        assert!(claude_trusts(&config, r"C:\Users\o\app"));
    }

    #[test]
    fn a_pinned_model_is_passed_to_claude_and_codex_only_and_must_read_back_the_same() {
        assert_eq!(
            model_args("claude", "claude-opus-5-5"),
            Some(vec!["--model".to_owned(), "claude-opus-5-5".to_owned()])
        );
        assert_eq!(
            model_args("codex", "gpt-5.6"),
            Some(vec!["--model".to_owned(), "gpt-5.6".to_owned()])
        );
        assert_eq!(model_args("opencode", "x"), None);
        assert_eq!(model_args("maho", "x"), None);
        assert!(model_matches("claude-opus-5-5", "claude-opus-5-5"));
        assert!(model_matches(" Claude-Opus-5-5 ", "claude-opus-5-5"));
        assert!(model_matches("claude-opus-5-5", "claude-opus-5-5[1m]"));
        assert!(!model_matches("claude-opus-5-5", "claude-haiku-5-5"));
        assert!(!model_matches("claude-opus-5", "claude-opus-5-5"));
        assert!(!model_matches("", ""));
    }
