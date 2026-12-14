use super::*;
use crate::ssh::runtime::{RemoteEnvironment, RemoteExecutor, RemotePlatform};
use crate::ssh::{SshAuthMethod, SshHost, SshHostSource};
use std::io::Write as _;
use std::path::Path;
use std::process::Command;

fn sample_host(id: &str) -> SshHost {
    SshHost {
        os: None,
        id: id.to_string(),
        label: "test-label".to_string(),
        hostname: "127.0.0.1".to_string(),
        username: None,
        port: None,
        identity_file: None,
        jump_host: None,
        source: SshHostSource::Config,
        auth_method: SshAuthMethod::Agent,
        disabled: None,
        shell: None,
    }
}

fn sample_posix_env(home: &str) -> RemoteEnvironment {
    RemoteEnvironment {
        os: None,
        platform: RemotePlatform::Posix,
        executor: RemoteExecutor::Sh,
        version: "Linux 6.1".to_string(),
        home: home.to_string(),
        temp: "/tmp".to_string(),
        git: true,
    }
}

fn sample_windows_env(home: &str) -> RemoteEnvironment {
    RemoteEnvironment {
        os: None,
        platform: RemotePlatform::Windows,
        executor: RemoteExecutor::Powershell,
        version: "Windows 10.0.19045".to_string(),
        home: home.to_string(),
        temp: "C:\\Temp".to_string(),
        git: true,
    }
}

#[test]
fn ssh_helper_setup_location_serde_round_trip() {
    let location = HelperLocation {
        executable: "/home/testuser/.ferryx/bin/ferryx-remote-helper".into(),
        root: "/home/testuser/.ferryx/helper/qa-host".into(),
    };
    let json = serde_json::to_string(&location).expect("serialize");
    let back: HelperLocation = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(location, back);
    assert!(json.contains("\"executable\":"));
    assert!(json.contains("\"root\":"));
}

#[test]
fn ssh_helper_setup_default_location_posix() {
    let host = sample_host("qa-host-1");
    let env = sample_posix_env("/home/testuser");
    let location = default_location(&host, &env).expect("default_location");

    assert!(location
        .executable
        .starts_with("/home/testuser/.ferryx/bin/"));
    assert!(location.root.starts_with("/home/testuser/.ferryx/helper/"));

    // Trailing slashes in home should be normalized
    let env_trailing = sample_posix_env("/home/testuser/");
    let location_trailing = default_location(&host, &env_trailing).expect("default_location");
    assert_eq!(location, location_trailing);

    // Platform validation checks
    assert!(env.platform.validate_path(&location.executable).is_ok());
    assert!(env.platform.validate_path(&location.root).is_ok());
}

#[test]
fn ssh_helper_setup_default_location_windows() {
    let host = sample_host("win-box");
    let env = sample_windows_env("C:\\Users\\testuser");
    let location = default_location(&host, &env).expect("default_location");

    assert!(location
        .executable
        .starts_with("C:\\Users\\testuser\\.ferryx\\bin\\"));
    assert!(location
        .root
        .starts_with("C:\\Users\\testuser\\.ferryx\\helper\\"));

    // Trailing slashes in home should be normalized
    let env_trailing = sample_windows_env("C:\\Users\\testuser\\");
    let location_trailing = default_location(&host, &env_trailing).expect("default_location");
    assert_eq!(location, location_trailing);

    assert!(env.platform.validate_path(&location.executable).is_ok());
    assert!(env.platform.validate_path(&location.root).is_ok());
}

#[test]
fn ssh_helper_setup_default_location_rejects_invalid_home() {
    let host = sample_host("qa-host");
    let invalid_posix = sample_posix_env("relative/home");
    assert!(default_location(&host, &invalid_posix).is_err());

    let invalid_windows = sample_windows_env("relative\\path");
    assert!(default_location(&host, &invalid_windows).is_err());
}

#[test]
fn ssh_helper_setup_host_id_collision_resistance() {
    let env = sample_posix_env("/home/testuser");
    let host1 = sample_host("a:b");
    let host2 = sample_host("a/b");
    let host3 = sample_host("a_b");
    let loc1 = default_location(&host1, &env).unwrap();
    let loc2 = default_location(&host2, &env).unwrap();
    let loc3 = default_location(&host3, &env).unwrap();

    assert_ne!(
        loc1.root, loc2.root,
        "host roots for 'a:b' and 'a/b' must not collide"
    );
    assert_ne!(
        loc1.root, loc3.root,
        "host roots for 'a:b' and 'a_b' must not collide"
    );
    assert_ne!(
        loc2.root, loc3.root,
        "host roots for 'a/b' and 'a_b' must not collide"
    );
}

#[tokio::test]
async fn ssh_helper_setup_install_rejects_missing_local_binary() {
    let host = sample_host("qa-host");
    let env = sample_posix_env("/home/testuser");
    let location = HelperLocation {
        executable: "/home/testuser/.ferryx/bin/ferryx-remote-helper".into(),
        root: "/home/testuser/.ferryx/helper/qa-host".into(),
    };
    let non_existent = Path::new("/nonexistent/binary/path/ferryx-helper");
    let result = install(&host, &env, &location, non_existent).await;
    assert!(result.is_err(), "installing missing local binary must fail");
    let err = result.unwrap_err();
    assert!(
        matches!(err.code, IpcErrorCode::IoError | IpcErrorCode::InvalidPath),
        "expected IoError or InvalidPath for missing binary, got {:?}",
        err.code
    );
}

#[tokio::test]
async fn ssh_helper_setup_install_rejects_empty_local_binary() {
    let temp_file = tempfile::NamedTempFile::new().expect("create temp file");
    let host = sample_host("qa-host");
    let env = sample_posix_env("/home/testuser");
    let location = HelperLocation {
        executable: "/home/testuser/.ferryx/bin/ferryx-remote-helper".into(),
        root: "/home/testuser/.ferryx/helper/qa-host".into(),
    };
    let result = install(&host, &env, &location, temp_file.path()).await;
    assert!(result.is_err(), "installing empty binary must fail");
}

#[tokio::test]
async fn ssh_helper_setup_ensure_started_rejects_invalid_paths() {
    let host = sample_host("qa-host");
    let env = sample_posix_env("/home/testuser");
    let location = HelperLocation {
        executable: "relative/executable".into(),
        root: "/home/testuser/.ferryx/helper/qa-host".into(),
    };
    let result = ensure_started(&host, &env, &location).await;
    assert!(result.is_err());
}

#[test]
fn ssh_helper_setup_readiness_parser_valid_ready() {
    let output = b"{\"event\":\"ready\",\"protocol\":1}\n";
    assert!(parse_ready_output(output).is_ok());

    let output_with_banners = b"Warning: banner text\n{\"event\":\"ready\",\"protocol\":1}\n";
    assert!(parse_ready_output(output_with_banners).is_ok());
}

#[test]
fn ssh_helper_setup_readiness_parser_rejects_malformed_json() {
    let output = b"just some text saying event ready protocol 1";
    let res = parse_ready_output(output);
    assert!(res.is_err());
    assert_eq!(res.unwrap_err().code, IpcErrorCode::IoError);
}

#[test]
fn ssh_helper_setup_readiness_parser_rejects_missing_ready_event() {
    let output = b"{\"event\":\"started\",\"protocol\":1}\n";
    let res = parse_ready_output(output);
    assert!(res.is_err());
    assert_eq!(res.unwrap_err().code, IpcErrorCode::IoError);
}

#[test]
fn ssh_helper_setup_ensure_started_exit_code_127_maps_to_missing_helper() {
    let location = HelperLocation {
        executable: "/home/u/.ferryx/bin/helper".into(),
        root: "/home/u/.ferryx/helper/qa".into(),
    };
    let raw_err =
        IpcError::new(IpcErrorCode::IoError, "exit 127").with_details(serde_json::json!({
            "stage": "execution",
            "exitCode": 127,
            "stderr": "sh: helper: not found",
        }));
    let mapped = map_ensure_started_error(raw_err, &location);
    assert_eq!(mapped.code, IpcErrorCode::CliExecutableNotFound);
    let details = mapped.details.as_ref().expect("details");
    assert_eq!(
        details.get("stage").and_then(serde_json::Value::as_str),
        Some("helper_missing")
    );
}

#[test]
fn ssh_helper_setup_ensure_started_exit_code_126_maps_to_unsupported_permissions() {
    let location = HelperLocation {
        executable: "/home/u/.ferryx/bin/helper".into(),
        root: "/home/u/.ferryx/helper/qa".into(),
    };
    let raw_err =
        IpcError::new(IpcErrorCode::IoError, "exit 126").with_details(serde_json::json!({
            "stage": "execution",
            "exitCode": 126,
            "stderr": "sh: helper: Permission denied",
        }));
    let mapped = map_ensure_started_error(raw_err, &location);
    assert_eq!(mapped.code, IpcErrorCode::Unsupported);
    let details = mapped.details.as_ref().expect("details");
    assert_eq!(
        details.get("stage").and_then(serde_json::Value::as_str),
        Some("helper_permissions")
    );
}

#[test]
fn ssh_helper_setup_ensure_started_windows_exit_1_with_sentinel_maps_to_missing_helper() {
    let location = HelperLocation {
        executable: r"C:\Users\u\.ferryx\bin\ferryx-remote-helper.exe".into(),
        root: r"C:\Users\u\.ferryx\helper\qa".into(),
    };
    // Windows OpenSSH normalizes non-zero exit codes to 1, but captures stderr sentinel
    let raw_err = IpcError::new(
        IpcErrorCode::IoError,
        "SSH command failed (exit 1): FERRYX_ERR_HELPER_MISSING",
    )
    .with_details(serde_json::json!({
        "stage": "execution",
        "exitCode": 1,
        "stderr": "FERRYX_ERR_HELPER_MISSING\r\n",
    }));
    let mapped = map_ensure_started_error(raw_err, &location);
    assert_eq!(mapped.code, IpcErrorCode::CliExecutableNotFound);
    let details = mapped.details.as_ref().expect("details");
    assert_eq!(
        details.get("stage").and_then(serde_json::Value::as_str),
        Some("helper_missing")
    );
    assert!(mapped.message.contains("not installed"));
}

#[test]
fn ssh_helper_setup_ensure_started_windows_exit_1_with_sentinel_maps_to_unsupported_permissions() {
    let location = HelperLocation {
        executable: r"C:\Users\u\.ferryx\bin\ferryx-remote-helper.exe".into(),
        root: r"C:\Users\u\.ferryx\helper\qa".into(),
    };
    let raw_err = IpcError::new(
        IpcErrorCode::IoError,
        "SSH command failed (exit 1): FERRYX_ERR_HELPER_NOT_EXECUTABLE",
    )
    .with_details(serde_json::json!({
        "stage": "execution",
        "exitCode": 1,
        "stderr": "FERRYX_ERR_HELPER_NOT_EXECUTABLE\r\n",
    }));
    let mapped = map_ensure_started_error(raw_err, &location);
    assert_eq!(mapped.code, IpcErrorCode::Unsupported);
    let details = mapped.details.as_ref().expect("details");
    assert_eq!(
        details.get("stage").and_then(serde_json::Value::as_str),
        Some("helper_permissions")
    );
}

#[test]
fn ssh_helper_setup_map_error_preserves_exit_255_transport_even_with_marker() {
    let location = HelperLocation {
        executable: "/home/u/.ferryx/bin/ferryx-remote-helper".into(),
        root: "/home/u/.ferryx/helper/qa".into(),
    };
    let raw_err = IpcError::new(
        IpcErrorCode::IoError,
        "SSH connection error: host unreachable FERRYX_ERR_HELPER_MISSING",
    )
    .with_details(serde_json::json!({
        "stage": "transport",
        "exitCode": 255,
        "stderr": "ssh: connect to host 1.2.3.4 port 22: Connection refused\nFERRYX_ERR_HELPER_MISSING",
    }));
    let mapped = map_ensure_started_error(raw_err.clone(), &location);
    assert_eq!(mapped.code, IpcErrorCode::IoError);
    assert_eq!(mapped.message, raw_err.message);
}

#[test]
fn ssh_helper_setup_map_error_rejects_contradictory_markers() {
    let location = HelperLocation {
        executable: "/home/u/.ferryx/bin/ferryx-remote-helper".into(),
        root: "/home/u/.ferryx/helper/qa".into(),
    };
    let raw_err = IpcError::new(IpcErrorCode::IoError, "exit 1 with both markers").with_details(
        serde_json::json!({
            "stage": "execution",
            "exitCode": 1,
            "stderr": "FERRYX_ERR_HELPER_MISSING\nFERRYX_ERR_HELPER_NOT_EXECUTABLE\n",
        }),
    );
    let mapped = map_ensure_started_error(raw_err.clone(), &location);
    assert_eq!(mapped.code, IpcErrorCode::IoError);

    let raw_err2 = IpcError::new(IpcErrorCode::IoError, "exit 126 with missing marker")
        .with_details(serde_json::json!({
            "stage": "execution",
            "exitCode": 126,
            "stderr": "FERRYX_ERR_HELPER_MISSING\n",
        }));
    let mapped2 = map_ensure_started_error(raw_err2.clone(), &location);
    assert_eq!(mapped2.code, IpcErrorCode::IoError);
}

#[test]
fn ssh_helper_setup_map_error_retains_diagnostic_cause() {
    let location = HelperLocation {
        executable: r"C:\Users\u\.ferryx\bin\ferryx-remote-helper.exe".into(),
        root: r"C:\Users\u\.ferryx\helper\qa".into(),
    };
    let raw_err = IpcError::new(IpcErrorCode::IoError, "SSH command failed (exit 1)").with_details(
        serde_json::json!({
            "stage": "execution",
            "exitCode": 1,
            "stderr": "FERRYX_ERR_HELPER_MISSING\r\n",
        }),
    );
    let mapped = map_ensure_started_error(raw_err, &location);
    assert_eq!(mapped.code, IpcErrorCode::CliExecutableNotFound);
    let details = mapped.details.as_ref().expect("details");
    let cause = details.get("cause").expect("cause must be preserved");
    assert_eq!(
        cause.get("exitCode").and_then(serde_json::Value::as_i64),
        Some(1)
    );
    assert!(cause
        .get("stderr")
        .and_then(serde_json::Value::as_str)
        .unwrap()
        .contains("FERRYX_ERR_HELPER_MISSING"));
}

#[test]
fn ssh_helper_setup_probe_state_serde_camel_case() {
    assert_eq!(
        serde_json::to_string(&HelperProbeState::Installed).unwrap(),
        "\"installed\""
    );
    assert_eq!(
        serde_json::to_string(&HelperProbeState::Missing).unwrap(),
        "\"missing\""
    );
    assert_eq!(
        serde_json::to_string(&HelperProbeState::Unknown).unwrap(),
        "\"unknown\""
    );
}

#[test]
fn ssh_helper_setup_probe_classifies_ready_marker_as_installed() {
    assert_eq!(
        classify_probe_result(Ok(b"FERRYX_HELPER_READY\n")),
        HelperProbeState::Installed
    );
}

#[test]
fn ssh_helper_setup_probe_reads_stdout_sentinels_when_exit_status_is_lost() {
    // A server that reports every command as exit 0 hands back the sentinel as plain stdout.
    assert_eq!(
        classify_probe_result(Ok(b"FERRYX_ERR_HELPER_MISSING\n")),
        HelperProbeState::Missing
    );
    assert_eq!(
        classify_probe_result(Ok(b"FERRYX_ERR_HELPER_NOT_EXECUTABLE\r\n")),
        HelperProbeState::Missing
    );

    let location = HelperLocation {
        executable: "/home/u/.ferryx/helper".into(),
        root: "/home/u/.ferryx/root".into(),
    };
    let missing_err = parse_ensure_started_output(b"FERRYX_ERR_HELPER_MISSING\n", &location)
        .expect_err("stdout missing sentinel must fail ensure_started");
    assert_eq!(missing_err.code, IpcErrorCode::CliExecutableNotFound);
    assert_eq!(
        missing_err
            .details
            .as_ref()
            .and_then(|d| d.get("stage"))
            .and_then(|v| v.as_str()),
        Some("helper_missing")
    );
    let perm_err = parse_ensure_started_output(b"FERRYX_ERR_HELPER_NOT_EXECUTABLE\n", &location)
        .expect_err("stdout not-executable sentinel must fail ensure_started");
    assert_eq!(perm_err.code, IpcErrorCode::Unsupported);
    assert_eq!(
        perm_err
            .details
            .as_ref()
            .and_then(|d| d.get("stage"))
            .and_then(|v| v.as_str()),
        Some("helper_permissions")
    );
}

#[cfg(unix)]
#[test]
fn ssh_helper_setup_posix_scripts_print_missing_sentinel_on_stdout() {
    let location = HelperLocation {
        executable: "/nonexistent-ferryx/helper".into(),
        root: "/nonexistent-ferryx/root".into(),
    };
    let env = RemoteEnvironment {
        os: None,
        platform: RemotePlatform::Posix,
        executor: RemoteExecutor::Sh,
        version: "Linux".into(),
        home: "/home/u".into(),
        temp: "/tmp".into(),
        git: true,
    };
    let output = std::process::Command::new("sh")
        .args(["-c", &probe_ready_script(&env, &location)])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(127));
    assert_eq!(
        stdout_sentinel(&output.stdout),
        Some("FERRYX_ERR_HELPER_MISSING")
    );
    assert_eq!(
        classify_probe_result(Ok(&output.stdout)),
        HelperProbeState::Missing
    );
}

#[test]
fn ssh_helper_setup_probe_classifies_missing_sentinel_as_missing() {
    let err = IpcError::new(
        IpcErrorCode::IoError,
        "SSH command failed (exit 1): FERRYX_ERR_HELPER_MISSING",
    )
    .with_details(serde_json::json!({
        "stage": "execution",
        "exitCode": 1,
        "stderr": "FERRYX_ERR_HELPER_MISSING\r\n",
    }));
    assert_eq!(classify_probe_result(Err(&err)), HelperProbeState::Missing);
}

#[test]
fn ssh_helper_setup_probe_classifies_not_executable_sentinel_as_missing() {
    let err = IpcError::new(
        IpcErrorCode::IoError,
        "SSH command failed (exit 1): FERRYX_ERR_HELPER_NOT_EXECUTABLE",
    )
    .with_details(serde_json::json!({
        "stage": "execution",
        "exitCode": 1,
        "stderr": "FERRYX_ERR_HELPER_NOT_EXECUTABLE\r\n",
    }));
    assert_eq!(classify_probe_result(Err(&err)), HelperProbeState::Missing);

    let posix_err =
        IpcError::new(IpcErrorCode::IoError, "exit 126").with_details(serde_json::json!({
            "stage": "execution",
            "exitCode": 126,
            "stderr": "sh: helper: Permission denied",
        }));
    assert_eq!(
        classify_probe_result(Err(&posix_err)),
        HelperProbeState::Missing
    );
}

#[test]
fn ssh_helper_setup_probe_classifies_timeout_as_unknown() {
    let err = runtime::error(
        IpcErrorCode::IoError,
        "transport",
        "SSH operation timed out",
    );
    assert_eq!(classify_probe_result(Err(&err)), HelperProbeState::Unknown);
}

#[test]
fn ssh_helper_setup_probe_classifies_unexpected_output_as_unknown() {
    assert_eq!(
        classify_probe_result(Ok(b"some unrelated output\n")),
        HelperProbeState::Unknown
    );
    let err = IpcError::new(IpcErrorCode::IoError, "SSH command failed (exit 2)").with_details(
        serde_json::json!({
            "stage": "execution",
            "exitCode": 2,
            "stderr": "unexpected failure",
        }),
    );
    assert_eq!(classify_probe_result(Err(&err)), HelperProbeState::Unknown);
}

#[cfg(unix)]
#[test]
fn ssh_helper_setup_process_start_rejects_symlink_root_without_writing_log() {
    let temp = tempfile::tempdir().expect("tempdir");
    let sentinel = temp.path().join("sentinel.txt");
    std::fs::write(&sentinel, b"ORIGINAL_SENTINEL_DATA").expect("write sentinel");

    let symlink_root = temp.path().join("symlink_root");
    std::os::unix::fs::symlink(&sentinel, &symlink_root).expect("create symlink");

    // Attempt start on symlink root
    let result = crate::ssh::helper_runtime::process::start(symlink_root, "qa-host".into(), false);
    assert!(result.is_err(), "start must fail on symlink root");

    // Sentinel must be completely untouched (not truncated or overwritten)
    let content = std::fs::read(&sentinel).expect("read sentinel");
    assert_eq!(content, b"ORIGINAL_SENTINEL_DATA");
}

#[test]
fn ssh_helper_setup_installed_version_parses_clean_version() {
    assert_eq!(
        parse_installed_version_output(b"2026.908.1\n"),
        Some("2026.908.1".to_string())
    );
    assert_eq!(
        parse_installed_version_output(b"ferryx-remote-helper 2026.908.1\n"),
        Some("2026.908.1".to_string())
    );
    assert_eq!(
        parse_installed_version_output(b"prefix 2026.908.1 \r\n"),
        Some("2026.908.1".to_string())
    );
}

#[test]
fn ssh_helper_setup_installed_version_rejects_unparseable_output() {
    assert_eq!(parse_installed_version_output(b""), None);
    assert_eq!(parse_installed_version_output(b"not a version"), None);
    assert_eq!(parse_installed_version_output(b"command not found\n"), None);
    assert_eq!(parse_installed_version_output(b"exit status 1\n"), None);
}

#[test]
fn ssh_helper_setup_decide_upgrade_matrix() {
    // Missing -> Install
    assert_eq!(
        decide_helper_upgrade(false, None, "2026.908.1"),
        HelperUpgradeDecision::Install
    );
    assert_eq!(
        decide_helper_upgrade(false, Some("2026.908.1"), "2026.908.1"),
        HelperUpgradeDecision::Install
    );

    // Installed, equal version -> NoOp
    assert_eq!(
        decide_helper_upgrade(true, Some("2026.908.1"), "2026.908.1"),
        HelperUpgradeDecision::NoOp
    );

    // Installed, different version -> Upgrade
    assert_eq!(
        decide_helper_upgrade(true, Some("2026.900.0"), "2026.908.1"),
        HelperUpgradeDecision::Upgrade
    );

    // Installed, unknown/None remote version -> Upgrade
    assert_eq!(
        decide_helper_upgrade(true, None, "2026.908.1"),
        HelperUpgradeDecision::Upgrade
    );
}

#[test]
fn ssh_helper_setup_build_upload_script_contains_expected_tokens() {
    let loc = HelperLocation {
        executable: "/home/user/.ferryx/bin/ferryx-remote-helper".into(),
        root: "/home/user/.ferryx/helper/test-host".into(),
    };
    let payload = b"test payload for upload";

    let posix = build_posix_upload_script(&loc, payload);
    assert!(posix.contains("FERRYX_HELPER_PAYLOAD_EOF"));
    assert!(posix.contains("base64"));
    assert!(posix.contains("endpoint.json"));
    assert!(!posix.contains("kill \"$pid\""));
    assert!(posix.contains("FERRYX_INSTALL_DEFERRED"));
    assert!(posix.contains("live_daemon"));
    assert!(posix.contains("FERRYX_INSTALL_OK"));
    assert!(posix.contains("mv -f"));
    assert!(posix.contains("chmod 700"));

    let win_loc = HelperLocation {
        executable: "C:\\Users\\user\\.ferryx\\bin\\ferryx-remote-helper.exe".into(),
        root: "C:\\Users\\user\\.ferryx\\helper\\test-host".into(),
    };
    let win = build_windows_upload_script(&win_loc, payload);
    assert!(win.contains("FromBase64String"));
    assert!(win.contains("endpoint.json"));
    assert!(!win.contains("taskkill"));
    assert!(win.contains("FERRYX_INSTALL_DEFERRED"));
    assert!(win.contains("live_daemon"));
    assert!(win.contains("FERRYX_INSTALL_OK"));
    assert!(win.contains(".old"));
    assert!(win.contains("Move"));
}

struct ChildGuard(Option<std::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(unix)]
#[test]
fn ssh_helper_setup_posix_upload_script_execution_test() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    let root_dir = dir.path().join("root");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&root_dir).unwrap();

    let exe_path = bin_dir.join("ferryx-remote-helper");
    let loc = HelperLocation {
        executable: exe_path.to_str().unwrap().to_string(),
        root: root_dir.to_str().unwrap().to_string(),
    };
    let payload = b"FERRYX_REMOTE_HELPER_TEST_BINARY_BYTES";

    let script = build_posix_upload_script(&loc, payload);

    let mut child = Command::new("sh")
        .args(["-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "script stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(&exe_path).unwrap(), payload);
}

fn resolve_test_bash() -> std::path::PathBuf {
    if cfg!(windows) {
        for path in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
        ] {
            let p = std::path::PathBuf::from(path);
            if p.is_file() {
                return p;
            }
        }
        if let Some(git) = std::env::var_os("PATH").and_then(|val| {
            std::env::split_paths(&val)
                .map(|dir| dir.join("git.exe"))
                .find(|path| path.is_file())
        }) {
            let mut cursor = git.parent();
            while let Some(dir) = cursor {
                let c1 = dir.join("bin").join("bash.exe");
                if c1.is_file() {
                    return c1;
                }
                let c2 = dir.join("usr").join("bin").join("bash.exe");
                if c2.is_file() {
                    return c2;
                }
                cursor = dir.parent();
            }
        }
        std::path::PathBuf::from("bash.exe")
    } else {
        std::path::PathBuf::from("sh")
    }
}

fn process_alive(pid: u32) -> bool {
    if cfg!(windows) {
        Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                &format!("if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        Command::new("sh")
            .args(["-c", &format!("kill -0 {pid}")])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

#[test]
fn posix_upload_script_skips_kill_for_foreign_process() {
    use std::process::{Command, Stdio};
    let base = std::env::temp_dir().join(format!(
        "ferryx-helper-test-{}-{}",
        std::process::id(),
        line!()
    ));
    std::fs::create_dir_all(base.join("bin")).unwrap();
    std::fs::create_dir_all(base.join("helper")).unwrap();
    let sleeper = if cfg!(windows) {
        Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    } else {
        Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let pid = sleeper.id();
    let _guard = ChildGuard(Some(sleeper));

    std::fs::write(
        base.join("helper/endpoint.json"),
        format!("{{\"pid\":{pid}}}"),
    )
    .unwrap();
    let loc = HelperLocation {
        executable: base
            .join("bin/ferryx-remote-helper")
            .to_string_lossy()
            .replace('\\', "/"),
        root: base.join("helper").to_string_lossy().replace('\\', "/"),
    };
    let script = build_posix_upload_script(&loc, b"PAYLOAD");
    let bash = resolve_test_bash();
    let mut child = Command::new(&bash)
        .args(["-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The identity check must refuse to kill an unrelated pid.
    assert!(process_alive(pid), "foreign process was killed");
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn posix_upload_script_never_kills_live_daemon_and_defers_upgrade() {
    use std::io::BufRead as _;
    use std::process::Stdio;
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path();
    std::fs::create_dir_all(base.join("bin")).unwrap();
    std::fs::create_dir_all(base.join("helper")).unwrap();
    let fake_helper = base.join("bin/ferryx-remote-helper");

    // Staged by a child process: `std::fs::copy` would leave a write descriptor
    // that a parallel test's fork can inherit, and the exec below would then fail
    // with ETXTBSY under thread contention.
    crate::test_support::stage_executable(
        &crate::test_support::remote_helper_binary(),
        &fake_helper,
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(base.join("helper"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
    }

    let mut daemon_child = Command::new(&fake_helper)
        .arg("daemon")
        .arg("--root")
        .arg(base.join("helper"))
        .args(["--host-id", "upgrade-preservation-test"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let daemon_pid = daemon_child.id();

    let stdout = daemon_child.stdout.take().unwrap();
    let _guard = ChildGuard(Some(daemon_child));
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        let result = reader.read_line(&mut line).map(|_| line);
        let _ = ready_tx.send(result);
    });
    let ready_line = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let ready: serde_json::Value = serde_json::from_str(&ready_line).unwrap();
    assert_eq!(ready["event"], "ready");

    let loc = HelperLocation {
        executable: fake_helper.to_string_lossy().to_string(),
        root: base.join("helper").to_string_lossy().to_string(),
    };
    let script = build_posix_upload_script(&loc, b"NEW_UNSAFE_PAYLOAD");
    let mut child = Command::new("sh")
        .args(["-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "script failed; stderr: {stderr}, stdout: {stdout}"
    );

    // CRITICAL: Live helper daemon process MUST NOT be killed!
    assert!(
        process_alive(daemon_pid),
        "helper daemon process was killed! Upgrade must NEVER kill active existing daemon/PTYs"
    );

    // CRITICAL: Executable on disk was NOT overwritten!
    assert_ne!(
        std::fs::read(&fake_helper).unwrap(),
        b"NEW_UNSAFE_PAYLOAD",
        "helper binary was overwritten while live daemon was running"
    );

    // Structured fields assertion (machine contracts only, no prose assertions)
    let err = parse_install_output(&output.stdout, &loc).expect_err("must defer");
    assert_eq!(err.code, IpcErrorCode::Unsupported);
    let details = err.details.expect("details");
    assert_eq!(details["stage"], "helper_upgrade_deferred");
    assert_eq!(details["reason"], "live_daemon");
    assert_eq!(details["pid"], daemon_pid);
    assert_eq!(details["executable"].as_str(), fake_helper.to_str());
    assert_eq!(details["root"].as_str(), base.join("helper").to_str());

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn calver_parse_and_upgrade_decision_never_downgrades_newer_remote() {
    assert_eq!(parse_calver_version("2026.917.1"), Some((2026, 917, 1)));
    assert_eq!(parse_calver_version("x.1.2"), None);
    assert_eq!(parse_calver_version("1.2"), None);
    // Remote strictly newer than the bundle: no downgrade offer.
    assert_eq!(
        decide_helper_upgrade(true, Some("2026.918.1"), "2026.917.1"),
        HelperUpgradeDecision::NoOp
    );
    // Bundle strictly newer than the remote: upgrade.
    assert_eq!(
        decide_helper_upgrade(true, Some("2026.917.0"), "2026.917.1"),
        HelperUpgradeDecision::Upgrade
    );
    // Unparseable remote version keeps the conservative upgrade offer.
    assert_eq!(
        decide_helper_upgrade(true, Some("bogus"), "2026.917.1"),
        HelperUpgradeDecision::Upgrade
    );
}

#[test]
fn windows_upload_script_verifies_identity_and_restores_on_failure() {
    let loc = HelperLocation {
        executable: "C:\\Users\\t\\.ferryx\\bin\\ferryx-remote-helper.exe".to_string(),
        root: "C:\\Users\\t\\.ferryx\\helper\\h".to_string(),
    };
    let script = build_windows_upload_script(&loc, b"X");
    assert!(!script.contains("taskkill"));
    assert!(script.contains("Get-Process -Id $ep.pid"));
    assert!(script.contains("ProcessName -eq 'ferryx-remote-helper'"));
    assert!(script.contains("FERRYX_INSTALL_DEFERRED"));
    assert!(script.contains("live_daemon"));
    assert!(script.contains("[System.IO.File]::Move($old, $dest)"));
}

#[test]
fn ssh_helper_setup_parse_install_output_success() {
    let loc = HelperLocation {
        executable: "/bin/helper".into(),
        root: "/root".into(),
    };
    let stdout = b"Warning: test banner\nFERRYX_INSTALL_OK\n";
    assert!(parse_install_output(stdout, &loc).is_ok());
}

#[test]
fn ssh_helper_setup_parse_install_output_rejects_prefix_match() {
    let loc = HelperLocation {
        executable: "/bin/helper".into(),
        root: "/root".into(),
    };
    // Exact match contract: starts_with is NOT enough
    let stdout = b"FERRYX_INSTALL_OK_EXTRA_GARBAGE\n";
    let err = parse_install_output(stdout, &loc).expect_err("must reject non-exact match");
    assert_eq!(err.code, IpcErrorCode::IoError);
}

#[test]
fn ssh_helper_setup_parse_install_output_deferred_live_daemon() {
    let loc = HelperLocation {
        executable: "/home/u/.ferryx/bin/helper".into(),
        root: "/home/u/.ferryx/helper/h1".into(),
    };
    let stdout = b"FERRYX_INSTALL_DEFERRED:{\"reason\":\"live_daemon\",\"pid\":1234}\n";
    let err = parse_install_output(stdout, &loc).expect_err("must defer");
    assert_eq!(err.code, IpcErrorCode::Unsupported);
    let details = err.details.expect("details");
    // Machine contracts only: test structured fields, never pin whole prose message
    assert_eq!(details["stage"], "helper_upgrade_deferred");
    assert_eq!(details["reason"], "live_daemon");
    assert_eq!(details["pid"], 1234);
    assert_eq!(details["executable"], "/home/u/.ferryx/bin/helper");
    assert_eq!(details["root"], "/home/u/.ferryx/helper/h1");
}

#[test]
fn ssh_helper_setup_parse_install_output_rejects_unknown_deferred_reason() {
    let loc = HelperLocation {
        executable: "/bin/helper".into(),
        root: "/root".into(),
    };
    // Unknown reason must error and never fallback to a default
    let stdout =
        b"FERRYX_INSTALL_DEFERRED:{\"reason\":\"unsupported_future_reason\",\"pid\":1234}\n";
    let err = parse_install_output(stdout, &loc).expect_err("must error on unknown reason");
    assert_eq!(err.code, IpcErrorCode::InternalError);
}

#[test]
fn ssh_helper_setup_parse_install_output_rejects_missing_marker() {
    let loc = HelperLocation {
        executable: "/bin/helper".into(),
        root: "/root".into(),
    };
    let stdout = b"Error: unexpected failure without marker\n";
    let err = parse_install_output(stdout, &loc).expect_err("must error");
    assert_eq!(err.code, IpcErrorCode::IoError);
}

#[test]
fn ssh_helper_setup_qualified_location_coexists_with_default_and_predecessor() {
    let host = sample_host("qa-host-1");
    let env_posix = sample_posix_env("/home/testuser");
    let default_loc = default_location(&host, &env_posix).expect("default_location");
    let qualified_loc =
        qualified_location(&host, &env_posix, "2026.930.1").expect("qualified_location");

    // Must be completely isolated paths so new runtime never touches predecessor's binary or runtime root
    assert_ne!(default_loc.executable, qualified_loc.executable);
    assert_ne!(default_loc.root, qualified_loc.root);
    assert!(qualified_loc
        .executable
        .contains("/.ferryx/versions/2026.930.1/bin/"));
    assert!(qualified_loc.root.contains("/.ferryx/r/2026.930.1/"));

    let env_win = sample_windows_env("C:\\Users\\testuser");
    let default_win = default_location(&host, &env_win).expect("default_win");
    let qualified_win = qualified_location(&host, &env_win, "2026.930.1").expect("qualified_win");

    assert_ne!(default_win.executable, qualified_win.executable);
    assert_ne!(default_win.root, qualified_win.root);
    assert!(qualified_win
        .executable
        .contains("\\.ferryx\\versions\\2026.930.1\\bin\\"));
    assert!(qualified_win.root.contains("\\.ferryx\\r\\2026.930.1\\"));

    // Verify upload script preserves live predecessor when installing to qualified location
    let script = build_posix_upload_script(&qualified_loc, b"QUALIFIED_PAYLOAD");
    assert!(script.contains(&direct::quote_posix(&qualified_loc.executable)));
    assert!(script.contains(&direct::quote_posix(&qualified_loc.root)));
    assert!(!script.contains(&direct::quote_posix(&default_loc.executable)));
}

#[test]
fn ssh_helper_setup_qualified_location_keeps_stable_executable_on_macos() {
    let host = sample_host("qa-mac-1");
    let mut env_mac = sample_posix_env("/Users/testuser");
    env_mac.os = Some(crate::remote::machine_protocol::Platform::Macos);
    env_mac.version = "Darwin".to_string();

    let v1 = qualified_location(&host, &env_mac, "2026.1207.1").expect("v1 location");
    let v2 = qualified_location(&host, &env_mac, "2026.1209.1").expect("v2 location");
    assert_eq!(
        v1.executable,
        "/Users/testuser/.ferryx/bin/ferryx-remote-helper"
    );
    assert_eq!(v2.executable, v1.executable);
    assert_ne!(v1.root, v2.root);
    assert!(v1.root.contains("/.ferryx/r/2026.1207.1/"));
    assert!(v2.root.contains("/.ferryx/r/2026.1209.1/"));
}

#[test]
fn ssh_helper_setup_qualified_runtime_root_fits_unix_socket_limit() {
    // macOS rejects a Unix socket path at 104 bytes, so the qualified runtime root is
    // host-digest compact instead of slug-shaped; these homes (in bytes) must all
    // fit, including a 37-byte home at the stated bound.
    for home in [
        "/home/indo",
        "/home/indosaram",
        "/Users/i552267",
        "/Users/firstname.lastname",
        "/home/abcdefghijklmnopqrstuvwxyz01234",
    ] {
        assert!(home.len() <= 37, "home must stay within the stated bound");
        let host = sample_host("provision-first-spawn");
        let env = sample_posix_env(home);
        let location = qualified_location(&host, &env, "2026.930.1").expect("qualified_location");
        let socket = Path::new(&location.root).join("helper.sock");
        assert!(
            socket.to_string_lossy().len() < 104,
            "helper socket path exceeds the Unix limit: {}",
            socket.display()
        );
        assert!(location.root.contains("/.ferryx/r/2026.930.1/"));
        let digest = location.root.rsplit('/').next().expect("digest component");
        assert_eq!(digest.len(), 32);
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));
    }

    // Separator variants stay collision-resistant in the compact root.
    let env = sample_posix_env("/home/indo");
    let roots: Vec<String> = ["a:b", "a/b", "a_b"]
        .iter()
        .map(|id| {
            qualified_location(&sample_host(id), &env, "2026.930.1")
                .expect("qualified_location")
                .root
        })
        .collect();
    assert_ne!(roots[0], roots[1]);
    assert_ne!(roots[0], roots[2]);
    assert_ne!(roots[1], roots[2]);
}

#[test]
fn windows_upload_script_avoids_here_strings_on_stdin() {
    // The script is piped to `<shell> -Command -`, and that stdin mode silently
    // discards multi-line here-strings (exit 0, no output, no marker), so the
    // payload has to be a single newline-free single-quoted literal.
    let location = HelperLocation {
        executable: "C:\\u\\.ferryx\\versions\\v\\bin\\ferryx-remote-helper.exe".into(),
        root: "C:\\u\\.ferryx\\r\\v\\digest".into(),
    };
    let script = build_windows_upload_script(&location, b"payload-bytes");

    assert!(
        !script.contains("@'"),
        "windows upload must not open a here-string: {script}"
    );
    assert!(
        !script.contains("'@"),
        "windows upload must not close a here-string: {script}"
    );
    let literal_start =
        script.find("$b64 = '").expect("payload assignment present") + "$b64 = '".len();
    let literal_end = literal_start
        + script[literal_start..]
            .find('\'')
            .expect("payload literal terminated");
    let literal = &script[literal_start..literal_end];
    assert!(
        !literal.contains('\n'),
        "the payload literal cannot span lines"
    );
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    assert_eq!(literal, STANDARD.encode(b"payload-bytes"));
}

#[test]
fn windows_install_uploads_through_raw_stdin_command_not_encodedcommand() {
    // Regression (live maho-win 2026-10-04): the Windows arm used to pass
    // "-Command -" through `RemoteExecutor::command`, which encodes it as an
    // `-EncodedCommand` script. The remote pwsh then decoded and executed a
    // program literally named `-Command` (exit 1), so every helper install on
    // Windows failed and no qualified helper could ever be provisioned there.
    let host = sample_host("ssh-maho-win");
    for executor in [RemoteExecutor::Powershell, RemoteExecutor::Pwsh] {
        let mut env = sample_windows_env("C:\\Users\\sook");
        env.executor = executor;
        let location = qualified_location(&host, &env, "2026.930.1").expect("qualified_location");
        let (cmd, input) = install_invocation(&env, &location, b"BINARY".to_vec());

        assert_eq!(
            cmd,
            format!(
                "{} -NoLogo -NoProfile -NonInteractive -Command -",
                executor.program()
            ),
            "windows upload must run in raw stdin mode for {}",
            executor.program()
        );
        assert!(
            !cmd.contains("-EncodedCommand"),
            "upload transport must not wrap the stdin marker as a script, got: {cmd}"
        );
        assert!(
            !input.is_empty(),
            "upload payload must stay attached to stdin"
        );
    }

    // Document why the raw path exists: `command` is script-encoding by design,
    // so the stdin-mode helper must bypass it.
    for executor in [RemoteExecutor::Powershell, RemoteExecutor::Pwsh] {
        let encoded = executor.command("-Command -");
        assert!(
            encoded.contains("-EncodedCommand"),
            "executor.command is expected to wrap scripts: {encoded}"
        );
    }
}

#[test]
fn ssh_helper_setup_probe_locations_checks_qualified_before_default() {
    let host = sample_host("qa-host-probe");
    let env_posix = sample_posix_env("/home/testuser");
    let locs = probe_locations(&host, &env_posix).expect("probe_locations posix");
    assert_eq!(
        locs.len(),
        2,
        "must include both qualified and default locations"
    );

    let expected_qualified = qualified_location(
        &host,
        &env_posix,
        crate::ssh::helper_runtime::process::HELPER_VERSION,
    )
    .expect("qualified_location posix");
    let expected_default = default_location(&host, &env_posix).expect("default_location posix");

    assert_eq!(
        locs[0], expected_qualified,
        "first candidate must be version-qualified location"
    );
    assert_eq!(
        locs[1], expected_default,
        "second candidate must be unversioned default location"
    );
    assert!(locs[0].executable.contains("/.ferryx/versions/"));
    assert!(!locs[1].executable.contains("/.ferryx/versions/"));

    let env_win = sample_windows_env("C:\\Users\\testuser");
    let locs_win = probe_locations(&host, &env_win).expect("probe_locations windows");
    assert_eq!(
        locs_win.len(),
        2,
        "must include qualified and default for windows"
    );
    let expected_win_qualified = qualified_location(
        &host,
        &env_win,
        crate::ssh::helper_runtime::process::HELPER_VERSION,
    )
    .expect("qualified_location win");
    let expected_win_default = default_location(&host, &env_win).expect("default_location win");
    assert_eq!(locs_win[0], expected_win_qualified);
    assert_eq!(locs_win[1], expected_win_default);
}

#[tokio::test]
async fn ssh_helper_setup_probe_and_version_routing_qualified_present_default_absent() {
    let host = sample_host("qa-host-probe-qualified");
    let env_posix = sample_posix_env("/home/testuser");
    let qualified_posix = qualified_location(
        &host,
        &env_posix,
        crate::ssh::helper_runtime::process::HELPER_VERSION,
    )
    .expect("posix qualified_location");
    let default_posix = default_location(&host, &env_posix).expect("posix default_location");
    let quoted_qualified_posix = direct::quote_posix(&qualified_posix.executable);
    let quoted_default_posix = direct::quote_posix(&default_posix.executable);

    let mut posix_probed = Vec::new();
    let state_posix = probe_ready_with(&host, &env_posix, |executor, script, _budget| {
        assert_eq!(executor, RemoteExecutor::Sh);
        if script.contains(&quoted_qualified_posix) {
            posix_probed.push("qualified");
            std::future::ready(Ok(b"FERRYX_HELPER_READY\n".to_vec()))
        } else if script.contains(&quoted_default_posix) {
            posix_probed.push("default");
            std::future::ready(Err(IpcError::new(
                IpcErrorCode::CliExecutableNotFound,
                "missing",
            )
            .with_details(serde_json::json!({
                "exitCode": 127,
                "stderr": "FERRYX_ERR_HELPER_MISSING\n",
            }))))
        } else {
            panic!("unexpected script: {script}");
        }
    })
    .await;
    assert_eq!(state_posix, HelperProbeState::Installed);
    assert_eq!(
        posix_probed,
        vec!["qualified"],
        "must find qualified helper on first probe and stop"
    );

    let mut posix_version_probed = Vec::new();
    let version_posix = installed_version_with(&host, &env_posix, |executor, script, _budget| {
        assert_eq!(executor, RemoteExecutor::Sh);
        if script.contains(&quoted_qualified_posix) {
            posix_version_probed.push("qualified");
            std::future::ready(Ok(format!(
                "ferryx-remote-helper {}\n",
                crate::ssh::helper_runtime::process::HELPER_VERSION
            )
            .into_bytes()))
        } else if script.contains(&quoted_default_posix) {
            posix_version_probed.push("default");
            std::future::ready(Err(IpcError::new(
                IpcErrorCode::CliExecutableNotFound,
                "missing",
            )
            .with_details(serde_json::json!({ "exitCode": 127 }))))
        } else {
            panic!("unexpected script: {script}");
        }
    })
    .await;
    assert_eq!(
        version_posix.as_deref(),
        Some(crate::ssh::helper_runtime::process::HELPER_VERSION)
    );
    assert_eq!(posix_version_probed, vec!["qualified"]);

    // Windows platform routing
    let env_win = sample_windows_env("C:\\Users\\testuser");
    let qualified_win = qualified_location(
        &host,
        &env_win,
        crate::ssh::helper_runtime::process::HELPER_VERSION,
    )
    .expect("win qualified_location");
    let default_win = default_location(&host, &env_win).expect("win default_location");
    let quoted_qualified_win = runtime::powershell_data(&qualified_win.executable);
    let quoted_default_win = runtime::powershell_data(&default_win.executable);

    let mut win_probed = Vec::new();
    let state_win = probe_ready_with(&host, &env_win, |executor, script, _budget| {
        assert_eq!(executor, RemoteExecutor::Powershell);
        if script.contains(&quoted_qualified_win) {
            win_probed.push("qualified");
            std::future::ready(Ok(b"FERRYX_HELPER_READY\n".to_vec()))
        } else if script.contains(&quoted_default_win) {
            win_probed.push("default");
            std::future::ready(Err(IpcError::new(
                IpcErrorCode::CliExecutableNotFound,
                "missing",
            )
            .with_details(serde_json::json!({
                "exitCode": 127,
                "stderr": "FERRYX_ERR_HELPER_MISSING\n",
            }))))
        } else {
            panic!("unexpected script: {script}");
        }
    })
    .await;
    assert_eq!(state_win, HelperProbeState::Installed);
    assert_eq!(win_probed, vec!["qualified"]);

    let mut win_version_probed = Vec::new();
    let version_win = installed_version_with(&host, &env_win, |executor, script, _budget| {
        assert_eq!(executor, RemoteExecutor::Powershell);
        if script.contains(&quoted_qualified_win) {
            win_version_probed.push("qualified");
            std::future::ready(Ok(format!(
                "ferryx-remote-helper {}\n",
                crate::ssh::helper_runtime::process::HELPER_VERSION
            )
            .into_bytes()))
        } else if script.contains(&quoted_default_win) {
            win_version_probed.push("default");
            std::future::ready(Err(IpcError::new(
                IpcErrorCode::CliExecutableNotFound,
                "missing",
            )
            .with_details(serde_json::json!({ "exitCode": 127 }))))
        } else {
            panic!("unexpected script: {script}");
        }
    })
    .await;
    assert_eq!(
        version_win.as_deref(),
        Some(crate::ssh::helper_runtime::process::HELPER_VERSION)
    );
    assert_eq!(win_version_probed, vec!["qualified"]);
}

#[tokio::test]
async fn ssh_helper_setup_probe_and_version_routing_qualified_missing_default_present() {
    let host = sample_host("qa-host-probe-fallback");
    let env_posix = sample_posix_env("/home/testuser");
    let qualified_posix = qualified_location(
        &host,
        &env_posix,
        crate::ssh::helper_runtime::process::HELPER_VERSION,
    )
    .expect("posix qualified_location");
    let default_posix = default_location(&host, &env_posix).expect("posix default_location");
    let quoted_qualified_posix = direct::quote_posix(&qualified_posix.executable);
    let quoted_default_posix = direct::quote_posix(&default_posix.executable);

    let mut posix_probed = Vec::new();
    let state_posix = probe_ready_with(&host, &env_posix, |executor, script, _budget| {
        assert_eq!(executor, RemoteExecutor::Sh);
        if script.contains(&quoted_qualified_posix) {
            posix_probed.push("qualified");
            std::future::ready(Err(IpcError::new(
                IpcErrorCode::CliExecutableNotFound,
                "missing",
            )
            .with_details(serde_json::json!({
                "exitCode": 127,
                "stderr": "FERRYX_ERR_HELPER_MISSING\n",
            }))))
        } else if script.contains(&quoted_default_posix) {
            posix_probed.push("default");
            std::future::ready(Ok(b"FERRYX_HELPER_READY\n".to_vec()))
        } else {
            panic!("unexpected script: {script}");
        }
    })
    .await;
    assert_eq!(state_posix, HelperProbeState::Installed);
    assert_eq!(
        posix_probed,
        vec!["qualified", "default"],
        "must probe qualified first, then fall back to default"
    );

    let mut posix_version_probed = Vec::new();
    let version_posix = installed_version_with(&host, &env_posix, |executor, script, _budget| {
        assert_eq!(executor, RemoteExecutor::Sh);
        if script.contains(&quoted_qualified_posix) {
            posix_version_probed.push("qualified");
            std::future::ready(Err(IpcError::new(
                IpcErrorCode::CliExecutableNotFound,
                "missing",
            )
            .with_details(serde_json::json!({ "exitCode": 127 }))))
        } else if script.contains(&quoted_default_posix) {
            posix_version_probed.push("default");
            std::future::ready(Ok(b"ferryx-remote-helper 2026.908.1\n".to_vec()))
        } else {
            panic!("unexpected script: {script}");
        }
    })
    .await;
    assert_eq!(version_posix.as_deref(), Some("2026.908.1"));
    assert_eq!(
        posix_version_probed,
        vec!["qualified", "default"],
        "must fall back to default version"
    );

    // Windows platform routing
    let env_win = sample_windows_env("C:\\Users\\testuser");
    let qualified_win = qualified_location(
        &host,
        &env_win,
        crate::ssh::helper_runtime::process::HELPER_VERSION,
    )
    .expect("win qualified_location");
    let default_win = default_location(&host, &env_win).expect("win default_location");
    let quoted_qualified_win = runtime::powershell_data(&qualified_win.executable);
    let quoted_default_win = runtime::powershell_data(&default_win.executable);

    let mut win_probed = Vec::new();
    let state_win = probe_ready_with(&host, &env_win, |executor, script, _budget| {
        assert_eq!(executor, RemoteExecutor::Powershell);
        if script.contains(&quoted_qualified_win) {
            win_probed.push("qualified");
            std::future::ready(Err(IpcError::new(
                IpcErrorCode::CliExecutableNotFound,
                "missing",
            )
            .with_details(serde_json::json!({
                "exitCode": 127,
                "stderr": "FERRYX_ERR_HELPER_MISSING\n",
            }))))
        } else if script.contains(&quoted_default_win) {
            win_probed.push("default");
            std::future::ready(Ok(b"FERRYX_HELPER_READY\n".to_vec()))
        } else {
            panic!("unexpected script: {script}");
        }
    })
    .await;
    assert_eq!(state_win, HelperProbeState::Installed);
    assert_eq!(win_probed, vec!["qualified", "default"]);

    let mut win_version_probed = Vec::new();
    let version_win = installed_version_with(&host, &env_win, |executor, script, _budget| {
        assert_eq!(executor, RemoteExecutor::Powershell);
        if script.contains(&quoted_qualified_win) {
            win_version_probed.push("qualified");
            std::future::ready(Err(IpcError::new(
                IpcErrorCode::CliExecutableNotFound,
                "missing",
            )
            .with_details(serde_json::json!({ "exitCode": 127 }))))
        } else if script.contains(&quoted_default_win) {
            win_version_probed.push("default");
            std::future::ready(Ok(b"ferryx-remote-helper 2026.908.1\n".to_vec()))
        } else {
            panic!("unexpected script: {script}");
        }
    })
    .await;
    assert_eq!(version_win.as_deref(), Some("2026.908.1"));
    assert_eq!(win_version_probed, vec!["qualified", "default"]);
}

#[cfg(unix)]
#[test]
fn posix_upload_script_fails_and_does_not_corrupt_destination_on_decode_failure() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    let root_dir = dir.path().join("root");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&root_dir).unwrap();

    let exe_path = bin_dir.join("ferryx-remote-helper");
    let existing_bytes = b"PRE_EXISTING_VALID_HELPER_BINARY";
    std::fs::write(&exe_path, existing_bytes).unwrap();

    let loc = HelperLocation {
        executable: exe_path.to_str().unwrap().to_string(),
        root: root_dir.to_str().unwrap().to_string(),
    };

    let script = build_posix_upload_script(&loc, b"");

    let mut child = Command::new("sh")
        .args(["-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();

    assert!(
        !output.status.success(),
        "upload script must exit non-zero on decode failure"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains(INSTALL_READY_MARKER),
        "script must not emit FERRYX_INSTALL_OK on decode failure"
    );
    assert_eq!(
        std::fs::read(&exe_path).unwrap(),
        existing_bytes,
        "destination binary must not be corrupted by failed upload"
    );
}

#[test]
fn windows_upload_script_grants_acl_via_sid_with_domain_and_username_fallback() {
    let loc = HelperLocation {
        executable: "C:\\Users\\t\\.ferryx\\bin\\ferryx-remote-helper.exe".to_string(),
        root: "C:\\Users\\t\\.ferryx\\helper\\h".to_string(),
    };
    let script = build_windows_upload_script(&loc, b"TEST_PAYLOAD");
    assert!(
        script.contains("WindowsIdentity]::GetCurrent()"),
        "script must resolve WindowsIdentity for SID-based ACL grant"
    );
    assert!(
        script.contains("$identity.User.Value"),
        "script must use identity SID value"
    );
    assert!(
        script.contains("\"$($userAcc):(F)\""),
        "grant argument must delimit the variable before the permission colon"
    );
    assert!(
        script.contains("$env:USERDOMAIN"),
        "script must support domain-qualified fallback"
    );
    assert!(
        script.contains("$env:USERNAME"),
        "script must maintain legacy username fallback"
    );
}

/// The GUI starts the bundled helper with `--upgrade-older`, so a live helper of an older version
/// is replaced (in place on Unix, retired on Windows) instead of left running beside it.
#[cfg(unix)]
#[test]
fn ssh_helper_setup_start_asks_the_helper_to_replace_older_generations() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("ferryx-remote-helper");
    std::fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = dir.path().join("r").join("2026.1.2").join("digest");
    let location = HelperLocation {
        executable: exe.to_string_lossy().into_owned(),
        root: root.to_string_lossy().into_owned(),
    };

    let script = start_script(
        &sample_host("host-a"),
        &sample_posix_env("/home/u"),
        &location,
    );
    let output = Command::new("sh").arg("-c").arg(&script).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let argv: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(
        argv,
        [
            "start",
            "--root",
            location.root.as_str(),
            "--host-id",
            "host-a",
            "--upgrade-older",
        ]
    );
}

#[test]
fn ssh_helper_setup_windows_start_asks_the_helper_to_replace_older_generations() {
    let location = qualified_location(
        &sample_host("host-w"),
        &sample_windows_env("C:\\Users\\u"),
        "2026.1.2",
    )
    .unwrap();
    let script = start_script(
        &sample_host("host-w"),
        &sample_windows_env("C:\\Users\\u"),
        &location,
    );
    assert!(
        script.contains("& $exe start --root $root --host-id $hostId --upgrade-older"),
        "{script}"
    );
}
