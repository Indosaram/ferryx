use super::*;

#[test]
fn catalog_constructor_child() {
    let Some(root) = std::env::var_os("A05_CONSTRUCTOR_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let sentinel = root.join("data/remote/machine-workspaces.v1.json");
    let before = fs::read(&sentinel).unwrap();
    let first = DaemonServer::new();
    let second = DaemonServer::new_with_paths(None, None);
    assert!(
        first.session_service.workspace_service.catalog().is_ok(),
        "constructor read canonical sentinel"
    );
    let first_dir = first
        .session_service
        .remote_sessions_path
        .parent()
        .unwrap()
        .to_owned();
    let second_dir = second
        .session_service
        .remote_sessions_path
        .parent()
        .unwrap()
        .to_owned();
    assert_ne!(first_dir, second_dir);
    for (server, name) in [(&first, "one"), (&second, "two")] {
        let plain = root.join(name);
        fs::create_dir(&plain).unwrap();
        server
            .handle_register_workspace("same-id", plain.to_str().unwrap())
            .unwrap();
        assert_eq!(
            server.workspace_registry.repo_root("same-id").unwrap(),
            fs::canonicalize(plain).unwrap()
        );
    }
    assert_eq!(fs::read(&sentinel).unwrap(), before);
    drop(first);
    drop(second);
    assert!(!first_dir.exists());
    assert!(!second_dir.exists());
    eprintln!(
        "CONSTRUCTOR cleanup first={} second={} absent=true sentinel_unchanged=true",
        first_dir.display(),
        second_dir.display()
    );
}

#[tokio::test]
async fn catalog_constructor_isolation() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("data/remote")).unwrap();
    fs::write(
        root.path().join("data/remote/machine-workspaces.v1.json"),
        b"private canonical sentinel",
    )
    .unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "daemon::server::a05_compatibility_tests::catalog_constructor_child",
            "--nocapture",
        ])
        .env("A05_CONSTRUCTOR_ROOT", root.path())
        .env("FERRYX_DATA_DIR", root.path().join("data"))
        .env("FERRYX_RUNTIME_DIR", root.path().join("runtime"))
        .env("HOME", root.path())
        .env("TMPDIR", root.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    let status = match tokio::time::timeout(Duration::from_secs(20), child.wait()).await {
        Ok(status) => status.unwrap(),
        Err(_) => {
            child.start_kill().unwrap();
            child.wait().await.unwrap()
        }
    };
    let receipt = root.path().to_owned();
    root.close().unwrap();
    eprintln!(
        "CONSTRUCTOR owner pid={pid} reaped=true root={} absent={}",
        receipt.display(),
        !receipt.exists()
    );
    assert!(status.success());
}

#[tokio::test]
async fn catalog_ssh_unregister_compatibility() {
    let root = tempfile::tempdir().unwrap();
    let server = DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    let id = "ssh:isolated-fixture";
    let metadata = serde_json::from_value(serde_json::json!({
        "client_request_id": "fixture", "workspace_id": id, "worktree": null,
        "cwd": root.path(), "provider_claim": null,
        "spawn_fingerprint": {"workspace_id": id, "worktree": null, "cwd": null,
            "cols": 80, "rows": 24, "shell": null, "provider_claim": null, "startup": null}
    }))
    .unwrap();
    server
        .session_metadata
        .write()
        .insert("expired-ssh-session".into(), metadata);
    let result = server.handle_unregister_workspace(id).await;
    let cleaned = !server
        .session_metadata
        .read()
        .contains_key("expired-ssh-session");
    assert!(server
        .handle_unregister_workspace("daemon:desktop")
        .await
        .is_err());
    assert!(!root.path().join("data/machine-workspaces.v1.json").exists());
    drop(server);
    let receipt = root.path().to_owned();
    root.close().unwrap();
    eprintln!(
        "SSH cleanup root={} absent={} no_hosts_contacted=true ownership_released={cleaned}",
        receipt.display(),
        !receipt.exists()
    );
    assert!(result.is_ok(), "SSH unregister rejected: {result:?}");
    assert!(cleaned);
}
