    use super::*;
    use crate::daemon::resource_usage::SessionResourceUsage;

    fn snapshot(paths: &[Option<&str>]) -> HostResourceSnapshot {
        HostResourceSnapshot {
            sampled_at_ms: 1,
            platform: "linux".into(),
            cpu_count: 4,
            cpu_utilization: None,
            cpu_idle_ratio: None,
            load_average_1m: None,
            memory_pressure: None,
            memory_total_bytes: None,
            memory_used_bytes: None,
            swap_total_bytes: None,
            swap_used_bytes: None,
            uptime_seconds: None,
            disk_total_bytes: None,
            disk_free_bytes: None,
            process_count: None,
            sessions: paths
                .iter()
                .enumerate()
                .map(|(index, path)| SessionResourceUsage {
                    session_id: format!("s{index}"),
                    pid: None,
                    worktree_path: path.map(str::to_owned),
                    cpu_percent: None,
                    resident_bytes: None,
                    process_count: None,
                    process_name: None,
                    processes: Vec::new(),
                })
                .collect(),
            top_processes: Vec::new(),
            host_addresses: Vec::new(),
            host_name: None,
            unavailable: vec![],
        }
    }

    #[test]
    fn redact_paths_keeps_only_the_worktree_directory_name() {
        let mut raw = snapshot(&[
            Some("/home/me/code/app/.ferryx-worktrees/ws/fix-login"),
            Some("/home/me/code/app"),
            None,
        ]);
        raw.sessions[0].process_name = Some("/usr/local/bin/rustc".into());
        raw.sessions[0].processes = vec![crate::daemon::resource_usage::ProcessResourceUsage {
            pid: 10,
            name: "/opt/bin/cargo".into(),
            cpu_percent: Some(5.0),
            resident_bytes: Some(1024),
        }];
        raw.top_processes = vec![crate::daemon::resource_usage::ProcessResourceUsage {
            pid: 20,
            name: "C:\\Program Files\\Tool\\worker.exe".into(),
            cpu_percent: None,
            resident_bytes: Some(2048),
        }];
        raw.host_name = Some("box\u{202e}\x1b.local".into());
        let redacted = redact_paths(raw);
        let paths: Vec<_> = redacted
            .sessions
            .iter()
            .map(|session| session.worktree_path.as_deref())
            .collect();
        assert_eq!(paths, vec![Some("fix-login"), Some("app"), None]);
        assert!(redacted
            .sessions
            .iter()
            .filter_map(|session| session.worktree_path.as_deref())
            .all(|path| !path.contains('/')));
        assert_eq!(redacted.sessions[0].process_name.as_deref(), Some("rustc"));
        assert_eq!(redacted.sessions[0].processes[0].name, "cargo");
        assert_eq!(redacted.top_processes[0].name, "worker.exe");
        assert_eq!(redacted.host_name.as_deref(), Some("box.local"));
    }

    #[test]
    fn the_placement_value_redacts_paths_and_names_held_cores() {
        let mut sample = snapshot(&[Some("/home/me/code/app/.ferryx-worktrees/ws/fix-login")]);
        sample.cpu_idle_ratio = Some(0.9);
        sample.load_average_1m = Some(99.0);
        let value = placement_value(sample);
        assert_eq!(value["sessions"][0]["worktreePath"], "fix-login");
        assert!(
            !value.to_string().contains("/home/me"),
            "no absolute path leaves: {value}"
        );
        assert!(value[HELD_CORES_FIELD]
            .as_f64()
            .is_some_and(|held| held >= 0.0));
        assert_eq!(value["cpuIdleRatio"], 0.9);
        let parsed: HostResourceSnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(
            parsed.cpu_count, 4,
            "the extra field does not break the snapshot type"
        );
    }

    #[tokio::test]
    async fn host_resources_reads_the_host_without_a_process_table() {
        let value = host_resources().await.expect("host reading");
        assert_eq!(value["platform"], std::env::consts::OS);
        assert_eq!(value["sessions"], serde_json::json!([]));
        assert!(value[HELD_CORES_FIELD].is_number());
        let unavailable: Vec<String> =
            serde_json::from_value(value["unavailable"].clone()).unwrap();
        // A pressure level is either reported or named missing, never invented.
        assert_eq!(
            value.get("memoryPressure").is_none(),
            unavailable.iter().any(|name| name == "memory_pressure")
        );
    }

    #[tokio::test]
    async fn http_route_samples_for_machine_control_and_refuses_everyone_else() {
        use crate::remote::auth::{DeviceAccessScope, DevicePermission};
        use futures_util::FutureExt;
        use std::time::Duration;

        let (data, daemon) = ferryx_foundation::blocking::run_blocking(|| {
            let data = tempfile::tempdir().unwrap();
            let daemon = crate::daemon::server::DaemonServer::new_with_paths(
                Some(data.path().join("config.json")),
                Some(data.path().join("auth.json")),
            );
            Ok((data, daemon))
        })
        .await
        .unwrap();
        let state = Arc::clone(daemon.remote_state());
        let auth = Arc::clone(&state.auth_manager);
        let (machine, mirror) = ferryx_foundation::blocking::run_blocking(move || {
            let pin = auth
                .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
                .unwrap();
            let machine = auth.exchange_pairing_code(&pin, "resources").unwrap().0;
            let pin = auth.issue_mirror_test_grant(DevicePermission::Control);
            let mirror = auth.exchange_pairing_code(&pin, "mirror").unwrap().0;
            Ok((machine, mirror))
        })
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, crate::remote::server::create_remote_router(state))
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });
        let outcome = std::panic::AssertUnwindSafe(async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap();
            let capabilities: serde_json::Value = client
                .get(format!("http://{addr}/api/v1/capabilities"))
                .bearer_auth(&machine)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(capabilities["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == RESOURCE_USAGE_CAPABILITY));
            assert!(capabilities["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == RESOURCE_PROCESSES_CAPABILITY));

            let url = format!("http://{addr}/api/v1/resources");
            let response = client.get(&url).bearer_auth(&machine).send().await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["cache-control"], "no-store");
            let snapshot: HostResourceSnapshot = response.json().await.unwrap();
            assert_eq!(snapshot.platform, std::env::consts::OS);
            assert!(snapshot.cpu_count >= 1);
            assert!(
                snapshot.memory_total_bytes.is_some()
                    || snapshot.unavailable.iter().any(|m| m == "memoryTotalBytes")
            );

            for (token, expected) in [("invalid", 401u16), (mirror.as_str(), 403)] {
                let response = client.get(&url).bearer_auth(token).send().await.unwrap();
                assert_eq!(response.status().as_u16(), expected, "token {token}");
            }
            let anonymous = client.get(&url).send().await.unwrap();
            assert_eq!(anonymous.status().as_u16(), 401);
        })
        .catch_unwind()
        .await;
        stop_tx.send(()).unwrap();
        server.await.unwrap();
        drop(daemon);
        ferryx_foundation::blocking::run_blocking(move || {
            data.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn http_process_routes_enforce_auth_protection_and_identity_checks() {
        use crate::daemon::resource_usage::ProcessListSnapshot;
        use crate::remote::auth::{DeviceAccessScope, DevicePermission};
        use futures_util::FutureExt;
        use std::time::Duration;

        let (data, daemon) = ferryx_foundation::blocking::run_blocking(|| {
            let data = tempfile::tempdir().unwrap();
            let daemon = crate::daemon::server::DaemonServer::new_with_paths(
                Some(data.path().join("config.json")),
                Some(data.path().join("auth.json")),
            );
            Ok((data, daemon))
        })
        .await
        .unwrap();
        let state = Arc::clone(daemon.remote_state());
        let auth = Arc::clone(&state.auth_manager);
        let (machine, mirror_view, mirror) = ferryx_foundation::blocking::run_blocking(move || {
            let pin = auth
                .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
                .unwrap();
            let machine = auth.exchange_pairing_code(&pin, "resources").unwrap().0;
            // Machine scope only permits Control permission; View is rejected at pairing time.
            assert!(auth
                .issue_test_grant(DevicePermission::View, DeviceAccessScope::Machine)
                .is_err());
            let pin = auth.issue_mirror_test_grant(DevicePermission::View);
            let mirror_view = auth.exchange_pairing_code(&pin, "mirror-viewer").unwrap().0;
            let pin = auth.issue_mirror_test_grant(DevicePermission::Control);
            let mirror = auth.exchange_pairing_code(&pin, "mirror").unwrap().0;
            Ok((machine, mirror_view, mirror))
        })
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, crate::remote::server::create_remote_router(state))
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });
        let outcome = std::panic::AssertUnwindSafe(async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap();

            let list_url = format!("http://{addr}/api/v1/resources/processes");
            let kill_url = format!("http://{addr}/api/v1/resources/processes/kill");

            // Auth gates on list & kill
            assert_eq!(client.get(&list_url).send().await.unwrap().status(), 401);
            assert_eq!(
                client
                    .get(&list_url)
                    .bearer_auth(&mirror)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403
            );
            assert_eq!(
                client
                    .get(&list_url)
                    .bearer_auth(&mirror_view)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403
            );
            assert_eq!(
                client
                    .post(&kill_url)
                    .json(&serde_json::json!({ "pid": 1 }))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                401
            );
            assert_eq!(
                client
                    .post(&kill_url)
                    .bearer_auth(&mirror)
                    .json(&serde_json::json!({ "pid": 1 }))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403
            );
            assert_eq!(
                client
                    .post(&kill_url)
                    .bearer_auth(&mirror_view)
                    .json(&serde_json::json!({ "pid": 1 }))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403
            );

            // Process list returns own PID marked protected
            let resp = client
                .get(&list_url)
                .bearer_auth(&machine)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.headers()["cache-control"], "no-store");
            let snapshot: ProcessListSnapshot = resp.json().await.unwrap();
            assert_eq!(snapshot.platform, std::env::consts::OS);
            let self_pid = std::process::id();
            let self_row = snapshot
                .processes
                .iter()
                .find(|p| p.pid == self_pid)
                .expect("current process should appear in list");
            assert!(self_row.protected);

            // Session filter query validation
            let bad_query = client
                .get(format!("{list_url}?sessionId="))
                .bearer_auth(&machine)
                .send()
                .await
                .unwrap();
            assert_eq!(bad_query.status(), 400);

            let unknown_session: ProcessListSnapshot = client
                .get(format!("{list_url}?sessionId=nonexistent"))
                .bearer_auth(&machine)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(unknown_session.processes.is_empty());

            // Invalid payloads & protected PIDs
            let zero_pid = client
                .post(&kill_url)
                .bearer_auth(&machine)
                .json(&serde_json::json!({ "pid": 0 }))
                .send()
                .await
                .unwrap();
            assert_eq!(zero_pid.status(), 400);
            let zero_body: serde_json::Value = zero_pid.json().await.unwrap();
            assert_eq!(zero_body["error"]["code"], "INVALID_REQUEST");

            let unknown_field = client
                .post(&kill_url)
                .bearer_auth(&machine)
                .json(&serde_json::json!({ "pid": 1, "extra": true }))
                .send()
                .await
                .unwrap();
            assert_eq!(unknown_field.status(), 400);

            for protected_pid in [1u32, self_pid] {
                let res = client
                    .post(&kill_url)
                    .bearer_auth(&machine)
                    .json(&serde_json::json!({ "pid": protected_pid }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(res.status(), 403, "pid {protected_pid} must be protected");
                let body: serde_json::Value = res.json().await.unwrap();
                assert_eq!(body["error"]["code"], "PROCESS_PROTECTED");
            }

            // Spawn a real child process and test mismatch -> kill -> not found
            #[cfg(unix)]
            let mut child = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("spawn sleep");
            #[cfg(windows)]
            let mut child = std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"])
                .spawn()
                .expect("spawn child");
            let child_pid = child.id();

            // Sample child's started_at directly via ResourceSampler (host-wide list is capped
            // at 1,000 rows so low-RSS `sleep` can sit past row 1,000 on busy workstations).
            let direct_probe = crate::daemon::resource_usage::SessionProbe {
                session_id: "test-http-kill-child".into(),
                worktree_path: None,
                pid: Some(child_pid),
            };
            let direct_snap =
                SAMPLER.sample_processes(&[direct_probe], Some("test-http-kill-child"), &[]);
            let started_at = direct_snap
                .processes
                .iter()
                .find(|p| p.pid == child_pid)
                .and_then(|p| p.started_at)
                .expect("spawned child should report started_at");

            let listed_raw: serde_json::Value = client
                .get(&list_url)
                .bearer_auth(&machine)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(
                listed_raw["unavailable"].is_array(),
                "unavailable must always serialize as an array"
            );
            let listed: ProcessListSnapshot = serde_json::from_value(listed_raw).unwrap();
            assert!(!listed.processes.is_empty());

            let mismatch = client
                .post(&kill_url)
                .bearer_auth(&machine)
                .json(&serde_json::json!({
                    "pid": child_pid,
                    "startedAt": started_at.wrapping_add(1),
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(mismatch.status(), 409);
            let mismatch_body: serde_json::Value = mismatch.json().await.unwrap();
            assert_eq!(mismatch_body["error"]["code"], "PROCESS_IDENTITY_MISMATCH");

            let killed = client
                .post(&kill_url)
                .bearer_auth(&machine)
                .json(&serde_json::json!({
                    "pid": child_pid,
                    "startedAt": started_at,
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(killed.status(), 200);
            assert_eq!(killed.headers()["cache-control"], "no-store");
            let killed_body: serde_json::Value = killed.json().await.unwrap();
            assert_eq!(killed_body["ok"], true);

            let _ = child.wait();

            let again = client
                .post(&kill_url)
                .bearer_auth(&machine)
                .json(&serde_json::json!({
                    "pid": child_pid,
                    "startedAt": started_at,
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(again.status(), 404);
            let again_body: serde_json::Value = again.json().await.unwrap();
            assert_eq!(again_body["error"]["code"], "PROCESS_NOT_FOUND");
        })
        .catch_unwind()
        .await;
        stop_tx.send(()).unwrap();
        server.await.unwrap();
        drop(daemon);
        ferryx_foundation::blocking::run_blocking(move || {
            data.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
