    use super::*;

    fn run_git_test(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn resolve_rev_parse_paths_resolves_relative_and_absolute_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let git_dir = repo.join(".git");
        let wt_git_dir = git_dir.join("worktrees").join("wt-feature");
        let nested = repo.join("nested");
        let wt = tmp.path().join("wt-feature");
        std::fs::create_dir_all(&wt_git_dir).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&wt).unwrap();

        let repo_canon = std::fs::canonicalize(&repo).unwrap();
        let git_dir_canon = std::fs::canonicalize(&git_dir).unwrap();
        let wt_git_dir_canon = std::fs::canonicalize(&wt_git_dir).unwrap();
        let nested_canon = std::fs::canonicalize(&nested).unwrap();
        let wt_canon = std::fs::canonicalize(&wt).unwrap();
        let expected_common = git_dir_canon.to_string_lossy().into_owned();

        // Main repo: git < 2.31 emits relative `.git` for --git-dir and --git-common-dir.
        let main_out = format!("{}\n.git\n.git", repo_canon.display());
        assert_eq!(
            resolve_rev_parse_paths(&repo_canon, &main_out),
            Some((
                repo_canon.clone(),
                git_dir_canon.clone(),
                expected_common.clone(),
            ))
        );

        // Subdirectory: relative `../.git` resolves back to the repo's canonical `.git`.
        let nested_out = format!("{}\n../.git\n../.git", repo_canon.display());
        let (top, resolved_gd, resolved_cd) =
            resolve_rev_parse_paths(&nested_canon, &nested_out).unwrap();
        assert_eq!(top, repo_canon);
        assert_ne!(top, nested_canon);
        assert_eq!(resolved_gd, git_dir_canon);
        assert_eq!(resolved_cd, expected_common);

        // Linked worktree: relative and absolute paths resolve identically.
        let wt_rel = format!(
            "{}\n../repo/.git/worktrees/wt-feature\n../repo/.git",
            wt_canon.display()
        );
        let wt_abs = format!(
            "{}\n{}\n{}",
            wt_canon.display(),
            wt_git_dir_canon.display(),
            git_dir_canon.display()
        );
        let expected_wt = Some((wt_canon.clone(), wt_git_dir_canon, expected_common));
        assert_eq!(resolve_rev_parse_paths(&wt_canon, &wt_rel), expected_wt);
        assert_eq!(resolve_rev_parse_paths(&wt_canon, &wt_abs), expected_wt);

        // Malformed or incomplete outputs return None so the fallback path handles them.
        assert_eq!(resolve_rev_parse_paths(&repo_canon, "only-one-line"), None);
        assert_eq!(resolve_rev_parse_paths(&repo_canon, "a\nb\nc\nd"), None);
        assert_eq!(resolve_rev_parse_paths(&repo_canon, "a\n\nc"), None);
    }

    #[test]
    fn parse_remote_origin_url_handles_common_and_fallback_configs() {
        assert_eq!(
            parse_remote_origin_url(
                "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = https://github.com/org/repo.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
            ),
            Some(Some("https://github.com/org/repo.git".to_owned()))
        );
        assert_eq!(
            parse_remote_origin_url("[core]\n\tbare = false\n[remote \"upstream\"]\n\turl = https://example.com/u.git\n"),
            Some(None)
        );
        assert_eq!(
            parse_remote_origin_url("[include]\n\tpath = extra.gitconfig\n[remote \"origin\"]\n\turl = https://example.com/r.git\n"),
            None
        );
        assert_eq!(
            parse_remote_origin_url("[extensions]\n\tworktreeConfig = true\n[remote \"origin\"]\n\turl = https://example.com/r.git\n"),
            None
        );
        assert_eq!(
            parse_remote_origin_url("[remote \"origin\"]\n\turl = \"https://example.com/r.git\"\n"),
            None
        );
        assert_eq!(
            parse_remote_origin_url(
                "[remote \"origin\"]\n\turl = https://a.test/1.git\n\turl = https://a.test/2.git\n"
            ),
            None
        );
        assert_eq!(
            parse_remote_origin_url("[remote.origin]\n\turl = https://example.com/r.git\n"),
            None
        );
    }

    #[test]
    fn registration_project_handles_unborn_committed_detached_worktree_and_plain() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let plain_canon = std::fs::canonicalize(&plain).unwrap();
        let plain_proj = registration_project("plain", &plain_canon).unwrap();
        assert_eq!(plain_proj.availability, Availability::Ready);
        assert!(plain_proj.git_root.is_none());
        assert!(plain_proj.git_common_dir.is_none());

        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo_canon = std::fs::canonicalize(&repo).unwrap();
        run_git_test(&repo_canon, &["init", "-b", "main"]);

        // Unborn repo: branch is known, head is None.
        let unborn = registration_project("repo", &repo_canon).unwrap();
        assert_eq!(unborn.availability, Availability::Ready);
        assert_eq!(unborn.git_branch.as_deref(), Some("main"));
        assert!(unborn.git_head.is_none());
        assert!(unborn.git_common_dir.is_some());
        assert!(unborn.git_remote.is_none());

        // Commit + origin remote with credentials to strip.
        std::fs::write(repo_canon.join("README.md"), "hello\n").unwrap();
        run_git_test(&repo_canon, &["add", "README.md"]);
        run_git_test(
            &repo_canon,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "init",
            ],
        );
        let head_sha = run_git_test(&repo_canon, &["rev-parse", "HEAD"]);
        run_git_test(
            &repo_canon,
            &[
                "remote",
                "add",
                "origin",
                "https://user:secret@example.com/org/repo.git?token=1#frag",
            ],
        );

        let committed = registration_project("repo", &repo_canon).unwrap();
        assert_eq!(committed.availability, Availability::Ready);
        assert_eq!(committed.git_branch.as_deref(), Some("main"));
        assert_eq!(committed.git_head.as_deref(), Some(head_sha.as_str()));
        assert_eq!(
            committed.git_remote.as_deref(),
            Some("https://example.com/org/repo.git")
        );

        // Subdirectory of git repo is Invalid.
        let subdir = repo_canon.join("nested");
        std::fs::create_dir_all(&subdir).unwrap();
        let subdir_canon = std::fs::canonicalize(&subdir).unwrap();
        let nested = registration_project("nested", &subdir_canon).unwrap();
        assert_eq!(nested.availability, Availability::Invalid);

        // Linked worktree shares git_common_dir and remote, tracks its own branch.
        let wt = tmp.path().join("wt-feature");
        run_git_test(
            &repo_canon,
            &["worktree", "add", "-b", "feat/probe", wt.to_str().unwrap()],
        );
        let wt_canon = std::fs::canonicalize(&wt).unwrap();
        let wt_proj = registration_project("wt", &wt_canon).unwrap();
        assert_eq!(wt_proj.availability, Availability::Ready);
        assert_eq!(wt_proj.git_common_dir, committed.git_common_dir);
        assert_eq!(wt_proj.git_branch.as_deref(), Some("feat/probe"));
        assert_eq!(wt_proj.git_head.as_deref(), Some(head_sha.as_str()));
        assert_eq!(
            wt_proj.git_remote.as_deref(),
            Some("https://example.com/org/repo.git")
        );

        // Detached HEAD: branch is None, head is still the commit OID.
        run_git_test(&wt_canon, &["checkout", "--detach", "HEAD"]);
        let detached = registration_project("wt", &wt_canon).unwrap();
        assert_eq!(detached.availability, Availability::Ready);
        assert!(detached.git_branch.is_none());
        assert_eq!(detached.git_head.as_deref(), Some(head_sha.as_str()));
    }

    #[tokio::test]
    async fn list_scoped_auto_prefers_desktop_local_snapshot_when_present() {
        let root = tempfile::tempdir().unwrap();
        let all_dir = root.path().join("all-project");
        let desktop_dir = root.path().join("desktop-project");
        std::fs::create_dir_all(&all_dir).unwrap();
        std::fs::create_dir_all(&desktop_dir).unwrap();
        let desktop_canon = std::fs::canonicalize(&desktop_dir).unwrap();

        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("data/config")),
            Some(root.path().join("data/auth")),
        );
        let state = server.remote_state().clone();
        let pin = state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "auto scope")
            .unwrap();
        let service = state.machine_services.as_ref().unwrap().workspaces.clone();
        service
            .register("all-ws", all_dir.to_str().unwrap())
            .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        let auto_query = || {
            axum::extract::Query(
                serde_json::from_value::<ProjectQuery>(serde_json::json!({"scope": "auto"}))
                    .unwrap(),
            )
        };

        // Without a desktop-local snapshot, scope=auto returns all projects with snapshot flag false.
        let resp = list_scoped(State(state.clone()), auto_query(), headers.clone()).await;
        assert_eq!(resp.status().as_u16(), 200);
        let without_snapshot: Projects =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 65536).await.unwrap())
                .unwrap();
        assert!(!without_snapshot.desktop_local_snapshot_exists);
        assert_eq!(without_snapshot.completeness, Completeness::Complete);
        assert_eq!(
            without_snapshot
                .projects
                .iter()
                .map(|p| p.workspace_id.as_str())
                .collect::<Vec<_>>(),
            vec!["all-ws"]
        );

        // Once a desktop-local snapshot exists, scope=auto returns desktopLocal directly.
        service
            .sync_desktop_local_projects(vec![
                super::super::workspace_catalog::DesktopLocalProject {
                    workspace_id: "desk-ws".into(),
                    repo_root: desktop_canon,
                },
            ])
            .unwrap();
        let resp = list_scoped(State(state.clone()), auto_query(), headers.clone()).await;
        assert_eq!(resp.status().as_u16(), 200);
        let with_snapshot: Projects =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 65536).await.unwrap())
                .unwrap();
        assert!(with_snapshot.desktop_local_snapshot_exists);
        assert_eq!(with_snapshot.completeness, Completeness::Complete);
        assert_eq!(
            with_snapshot
                .projects
                .iter()
                .map(|p| p.workspace_id.as_str())
                .collect::<Vec<_>>(),
            vec!["desk-ws"]
        );

        // Unknown scope values remain rejected with 400.
        let bad_query = axum::extract::Query(
            serde_json::from_value::<ProjectQuery>(serde_json::json!({"scope": "bogus"})).unwrap(),
        );
        let resp = list_scoped(State(state.clone()), bad_query, headers).await;
        assert_eq!(resp.status().as_u16(), 400);
    }
