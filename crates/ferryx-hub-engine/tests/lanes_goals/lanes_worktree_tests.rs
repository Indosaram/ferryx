    use ferryx_hub_engine::lanes::worktree::{git, merge_branches};

    #[tokio::test]
    async fn branches_are_merged_and_a_conflict_is_returned_without_a_trace() {
        let dir = std::env::temp_dir().join(format!("ferryx-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.as_path();
        git(repo, &["init", "-q", "-b", "main"]).await.unwrap();
        for (name, value) in [("user.name", "t"), ("user.email", "t@t")] {
            git(repo, &["config", name, value]).await.unwrap();
        }
        git(repo, &["commit", "-q", "--allow-empty", "-m", "init"])
            .await
            .unwrap();
        for (branch, file, text) in [
            ("a", "a.txt", "a"),
            ("b", "b.txt", "b"),
            ("c", "a.txt", "c"),
        ] {
            git(repo, &["checkout", "-q", "-b", branch, "main"])
                .await
                .unwrap();
            std::fs::write(repo.join(file), text).unwrap();
            git(repo, &["add", file]).await.unwrap();
            git(repo, &["commit", "-q", "-m", branch]).await.unwrap();
        }
        git(repo, &["checkout", "-q", "main"]).await.unwrap();
        let refused = merge_branches(repo, &["a".into(), "b".into(), "c".into()])
            .await
            .unwrap();
        assert_eq!(refused, ["c"]);
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "a");
        assert!(repo.join("b.txt").exists());
        assert_eq!(git(repo, &["status", "--porcelain"]).await.unwrap(), "");
        std::fs::remove_dir_all(&dir).unwrap();
    }
