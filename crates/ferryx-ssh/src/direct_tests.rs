use super::*;
use crate::{SshAuthMethod, SshHostSource};

fn key_host(hostname: &str) -> SshHost {
    SshHost {
        os: None,
        id: "t".into(),
        label: "t".into(),
        hostname: hostname.into(),
        username: None,
        port: None,
        // Key auth is only plannable with an absolute identity path; this test never touches
        // the file, it only has to survive the plan's own validation.
        identity_file: Some(
            std::env::temp_dir()
                .join("ferryx-test-identity")
                .to_string_lossy()
                .into_owned(),
        ),
        jump_host: None,
        source: SshHostSource::Manual,
        auth_method: SshAuthMethod::Key,
        disabled: None,
        shell: None,
    }
}

/// Reuse must be stated before the plan's own `ControlPath=none`, because OpenSSH honours the
/// first value it sees for a keyword. If this ordering inverts, every operation silently falls
/// back to a cold connection and the master becomes dead weight nobody notices.
#[test]
fn master_reuse_options_precede_the_plans_own_control_path() {
    let mut plan = ssh_plan(&key_host("example.test"), "true".into(), false)
        .expect("a key-auth host always yields a plan");
    let cold = plan.args.clone();
    use_master(&mut plan, std::path::Path::new("/run/ferryx/ssh/x.sock"));

    let reuse = plan
        .args
        .iter()
        .position(|arg| arg == "ControlPath=/run/ferryx/ssh/x.sock")
        .expect("the master socket must be named on the command line");
    let disabled = plan
        .args
        .iter()
        .position(|arg| arg == "ControlPath=none")
        .expect("the cold plan still carries its own ControlPath=none");
    assert!(
        reuse < disabled,
        "the master socket has to be the first ControlPath"
    );
    assert_eq!(plan.args.len(), cold.len() + 4);
    assert_eq!(
        plan.args.last(),
        cold.last(),
        "the remote command stays last"
    );
    assert!(plan.args.iter().any(|arg| arg == "ControlMaster=no"));
}

/// The fallback path is the one every host without a usable master takes, so it must remain
/// byte-identical to what shipped before this module existed.
#[test]
fn a_plan_without_a_master_is_untouched() {
    let plan = ssh_plan(&key_host("example.test"), "true".into(), false)
        .expect("a key-auth host always yields a plan");
    assert!(plan.args.iter().any(|arg| arg == "ControlPath=none"));
    assert!(plan.args.iter().any(|arg| arg == "ControlMaster=no"));
    assert!(!plan.args.iter().any(|arg| arg.starts_with("ControlPath=/")));
}

#[test]
fn diagnostic_colors_are_removed_without_changing_unicode() {
    assert_eq!(
        strip_ansi_colors("\u{1b}[31;1msh: 명령을 찾을 수 없습니다\u{1b}[0m"),
        "sh: 명령을 찾을 수 없습니다"
    );
    assert_eq!(
        strip_ansi_colors("plain [error]\nnext line"),
        "plain [error]\nnext line"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn failed_windows_probe_keeps_raw_stderr_but_displays_plain_text() {
    let raw = "\u{1b}[31;1msh: 명령을 찾을 수 없습니다\u{1b}[0m";
    let encoded = super::super::runtime::powershell_data(raw);
    let command = super::super::runtime::RemoteExecutor::Powershell
        .command(&format!("[Console]::Error.Write({encoded}); exit 7"));
    let mut args = command.split_whitespace();
    let plan = ShellCommandPlan {
        program: args.next().unwrap().into(),
        args: args.map(String::from).collect(),
    };
    let failure = bounded_output(&plan, Duration::from_secs(15))
        .await
        .unwrap_err();
    assert!(!failure.message.contains('\u{1b}'));
    let details = failure.details.unwrap();
    assert_eq!(details["stderr"], raw);
    assert_eq!(details["exitCode"], 7);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_finite_stdout_uses_tempfile_and_honors_output_bound() {
    let plan = ShellCommandPlan {
        program: "powershell.exe".into(),
        args: vec![
            "-NoProfile".into(),
            "-Command".into(),
            "$bytes = [Text.Encoding]::UTF8.GetBytes('finite-output'); [Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length); exit 0".into(),
        ],
    };
    assert_eq!(
        bounded_output_with_limit(&plan, Duration::from_secs(5), 32)
            .await
            .unwrap(),
        b"finite-output"
    );

    let plan = ShellCommandPlan {
        program: "powershell.exe".into(),
        args: vec![
            "-NoProfile".into(),
            "-Command".into(),
            "$bytes = [Text.Encoding]::UTF8.GetBytes('too-large-output'); [Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length); exit 0".into(),
        ],
    };
    let error = bounded_output_with_limit(&plan, Duration::from_secs(5), 4)
        .await
        .unwrap_err();
    assert!(error.message.contains("exceeds 4 bytes"));
}

#[cfg(windows)]
#[tokio::test]
async fn windows_finite_stdin_is_written_while_stdout_is_collected() {
    let plan = ShellCommandPlan {
        program: "powershell.exe".into(),
        args: vec![
            "-NoProfile".into(),
            "-Command".into(),
            "$inputBytes = [Console]::OpenStandardInput(); $outputBytes = [Console]::OpenStandardOutput(); $buffer = New-Object byte[] 4096; while (($count = $inputBytes.Read($buffer, 0, $buffer.Length)) -gt 0) { $outputBytes.Write($buffer, 0, $count) }; $outputBytes.Flush(); exit 0".into(),
        ],
    };
    assert_eq!(
        bounded_output_with_stdin(&plan, Duration::from_secs(5), b"stdin-payload\r\n".to_vec())
            .await
            .unwrap(),
        b"stdin-payload\r\n"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn windows_finite_collector_rejects_oversized_stderr() {
    let plan = ShellCommandPlan {
        program: "powershell.exe".into(),
        args: vec![
            "-NoProfile".into(),
            "-Command".into(),
            "[Console]::Error.Write('x' * 20000)".into(),
        ],
    };
    let error = bounded_output(&plan, Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(error.message.contains("SSH stderr exceeds 16384 bytes"));
}

#[cfg(windows)]
#[tokio::test]
async fn windows_finite_deadline_kills_and_reaps_exact_child_pid() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    let (stdout_file, child_stdout) = ferryx_foundation::blocking::run_blocking(|| {
        let file = tempfile::tempfile().map_err(|error| {
            ferryx_foundation::ipc_error::IpcError::new(
                ferryx_foundation::ipc_error::IpcErrorCode::IoError,
                error.to_string(),
            )
        })?;
        let child_file = file.try_clone().map_err(|error| {
            ferryx_foundation::ipc_error::IpcError::new(
                ferryx_foundation::ipc_error::IpcErrorCode::IoError,
                error.to_string(),
            )
        })?;
        Ok((std::sync::Arc::new(file), child_file))
    })
    .await
    .unwrap();
    let plan = ShellCommandPlan {
        program: "powershell.exe".into(),
        args: vec![
            "-NoProfile".into(),
            "-Command".into(),
            "Start-Sleep -Seconds 30".into(),
        ],
    };
    let child = spawn_child_with_stdout(&plan, Stdio::null(), Stdio::from(child_stdout)).unwrap();
    let pid = child.id().expect("spawned child has PID");
    let process = unsafe { OpenProcess(0x0010_0000, 0, pid) };
    assert!(!process.is_null());

    let result =
        collect_windows_output(child, stdout_file, Duration::from_millis(100), 64, None).await;
    let error = result.unwrap_err();
    assert!(error.message.contains("timed out"));
    let details = error.details.expect("timeout details");
    assert_eq!(details["stage"], "transport");
    assert_eq!(unsafe { WaitForSingleObject(process, 0) }, 0);
    unsafe {
        CloseHandle(process);
    }
}

#[cfg(windows)]
#[test]
fn windows_probe_timeout_preserves_bounded_stderr_details() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let error = timeout_error_with_stderr(b"probe stderr\n");
    let details = error.details.unwrap();
    assert_eq!(details["stage"], "transport");
    assert_eq!(details["stderr"], "probe stderr\n");
    assert_eq!(details["stderrBase64"], STANDARD.encode(b"probe stderr\n"));
    assert_eq!(details["encoding"], "utf-8");
}

fn host() -> SshHost {
    let identity_file = if cfg!(windows) {
        r"C:\keys\key with 'quote'"
    } else {
        "/keys/key with 'quote'"
    };
    SshHost {
        os: None,
        id: "host-one".into(),
        label: "Test host".into(),
        hostname: "example.test".into(),
        username: Some("user".into()),
        port: Some(2200),
        identity_file: Some(identity_file.into()),
        jump_host: Some("jump-user@bastion:2222".into()),
        source: SshHostSource::Manual,
        auth_method: SshAuthMethod::Key,
        disabled: None,
        shell: None,
    }
}

#[test]
fn ssh_reconnect_safety_plan_does_not_update_host_keys() {
    for interactive in [false, true] {
        let plan = ssh_plan(&host(), "true".into(), interactive).unwrap();
        assert!(plan
            .args
            .windows(2)
            .any(|args| args == ["-o", "UpdateHostKeys=no"]));
    }
}

#[test]
fn ssh_plan_bounds_connect_timeout_per_hop() {
    let mut direct = host();
    direct.jump_host = None;
    for interactive in [false, true] {
        let plan = ssh_plan(&direct, "true".into(), interactive).unwrap();
        assert!(
            plan.args
                .windows(2)
                .any(|args| args == ["-o", "ConnectTimeout=3"]),
            "ConnectTimeout must be 3 to allow OpenSSH to exit 255 before probe step deadline"
        );
        let plan = ssh_plan(&host(), "true".into(), interactive).unwrap();
        assert!(
            plan.args
                .windows(2)
                .any(|args| args == ["-o", "ConnectTimeout=10"]),
            "a jump host pays two handshakes, so a single hop's 3 s expires mid banner exchange"
        );
    }
}

#[test]
fn automated_commands_disable_tty_even_when_ssh_config_requests_one() {
    let plan = ssh_plan(&host(), "echo probe".into(), false).unwrap();
    assert!(plan.args.iter().any(|arg| arg == "-T"));
    assert!(!plan.args.iter().any(|arg| arg == "-tt"));
}

/// Host-key checking stays strict in every build; the QA known_hosts pin is the only addition.
#[test]
fn ssh_plan_keeps_strict_host_key_checking() {
    for interactive in [false, true] {
        let plan = ssh_plan(&host(), "true".into(), interactive).unwrap();
        assert!(plan
            .args
            .windows(2)
            .any(|args| args == ["-o", "StrictHostKeyChecking=yes"]));
        if !cfg!(feature = "local-split-qa") {
            assert!(
                !plan.args.iter().any(|arg| arg.contains("KnownHostsFile")),
                "{:?}",
                plan.args
            );
        }
    }
}

/// Q11: FERRYX_QA_SSH_KNOWN_HOSTS (local-split-qa only) names the private sshd's pinned
/// known_hosts; anything ssh would split or misread is refused rather than passed through.
#[cfg(feature = "local-split-qa")]
#[test]
fn qa_known_hosts_pin_is_strict_and_validated() {
    use std::ffi::OsString;
    assert_eq!(qa_known_hosts(None).unwrap(), None);
    assert_eq!(qa_known_hosts(Some(OsString::new())).unwrap(), None);
    let file = if cfg!(windows) {
        r"C:\qa\sshd\known_hosts"
    } else {
        "/qa/sshd/known_hosts"
    };
    assert_eq!(
        qa_known_hosts(Some(file.into())).unwrap().as_deref(),
        Some(file)
    );
    for bad in [
        "relative/known_hosts",
        "/qa/with space",
        "/qa/quo'te",
        "/qa/quo\"te",
        "/qa/new\nline",
    ] {
        let error = qa_known_hosts(Some(bad.into())).unwrap_err();
        assert_eq!(error.code, IpcErrorCode::InvalidPath, "{bad}");
    }

    let mut args = vec![
        "-o".to_string(),
        "StrictHostKeyChecking=yes".to_string(),
        "-T".to_string(),
    ];
    pin_known_hosts(&mut args, file);
    let (pinned, null) = if cfg!(windows) {
        ("C:/qa/sshd/known_hosts", "NUL")
    } else {
        (file, "/dev/null")
    };
    assert_eq!(
        args,
        [
            "-o".to_string(),
            format!("UserKnownHostsFile={pinned}"),
            "-o".to_string(),
            format!("GlobalKnownHostsFile={null}"),
            "-o".to_string(),
            "StrictHostKeyChecking=yes".to_string(),
            "-T".to_string(),
        ]
    );
}

#[test]
fn startup_plan_honors_saved_options_and_quotes_remote_root() {
    let h = host();
    let id_file = h.identity_file.clone().unwrap();
    let plan = shell_plan(&h, "/srv/project's space").expect("plan");
    let expected_program = crate::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_string());
    assert_eq!(plan.program, expected_program);
    assert!(plan.args.iter().any(|v| v == "-tt"));
    for pair in [
        ["-p", "2200"],
        ["-i", id_file.as_str()],
        ["-J", "jump-user@bastion:2222"],
    ] {
        assert!(plan.args.windows(2).any(|args| args == pair));
    }
    assert_eq!(plan.args[plan.args.len() - 2], "user@example.test");
    assert_eq!(
        plan.args.last().unwrap(),
        "[ -n \"${COLORTERM:-}\" ] || export COLORTERM=truecolor; \
         [ -n \"${TERM_PROGRAM:-}\" ] || export TERM_PROGRAM=ghostty; \
         [ -n \"${PI_IMAGE_PROTOCOL:-}\" ] || export PI_IMAGE_PROTOCOL=kitty; \
         cd '/srv/project'\\''s space' && exec \"${SHELL:-/bin/sh}\" -l"
    );
}

#[test]
fn upload_temp_command_rejects_names_that_could_escape_the_scratch_directory() {
    for name in [
        "",
        ".hidden.png",
        "../escape.png",
        "na me.png",
        "name$(id).png",
        "name';touch x;'.png",
        &"a".repeat(129),
    ] {
        assert!(
            upload_temp_command(name).is_err(),
            "expected rejection for {name:?}"
        );
    }
    assert!(upload_temp_command("7f3a-9b.png").is_ok());
}

#[cfg(unix)]
#[test]
fn upload_temp_command_writes_stdin_to_a_private_file_and_prints_its_path() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempfile::tempdir().expect("tempdir");
    let command = upload_temp_command("paste-1.png").expect("command");
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(&command)
        .env("TMPDIR", scratch.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run upload command");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(&[0x89, b'P', b'N', b'G', 0x00, 0xff])
        .expect("write payload");
    let output = child.wait_with_output().expect("wait");
    assert!(output.status.success());

    let printed = String::from_utf8(output.stdout).expect("utf-8 path");
    assert_eq!(
        printed,
        format!("{}/ferryx-paste/paste-1.png", scratch.path().display())
    );
    assert!(validate_remote_path(&printed).is_ok());
    assert_eq!(
        std::fs::read(&printed).expect("read uploaded file"),
        vec![0x89, b'P', b'N', b'G', 0x00, 0xff]
    );
    let mode = std::fs::metadata(scratch.path().join("ferryx-paste"))
        .expect("scratch metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
}

/// A blank or padded jump host is absent, not malformed. The saved field defaults to empty, so
/// rejecting it refused every ordinary host that never configured a bastion; the padded form is
/// normalized rather than passed through as `-J " bastion "`.
#[test]
fn a_blank_jump_host_is_absent_and_a_padded_one_is_planned() {
    for blank in ["", "   ", "\t"] {
        let mut h = host();
        h.jump_host = Some(blank.into());
        assert!(validate_host(&h).is_ok(), "{blank:?} must not be rejected");
        let argv = ssh_plan(&h, "true".into(), true).unwrap().args;
        assert!(
            !argv.iter().any(|arg| arg == "-J"),
            "{blank:?} must not reach the argv: {argv:?}"
        );
    }

    let mut padded = host();
    padded.jump_host = Some("  jump-user@bastion:2222  ".into());
    assert!(validate_host(&padded).is_ok());
    let argv = ssh_plan(&padded, "true".into(), true).unwrap().args;
    let jump_at = argv
        .iter()
        .position(|arg| arg == "-J")
        .expect("a -J option is planned");
    assert_eq!(argv[jump_at + 1], "jump-user@bastion:2222", "{argv:?}");

    // Injection through the padded field is still refused.
    let mut injected = host();
    injected.jump_host = Some("  -oProxyCommand=evil  ".into());
    assert!(validate_host(&injected).is_err());
}

#[test]
fn unsafe_connection_tokens_and_paths_are_rejected() {
    for hostname in [
        "-oProxyCommand=touch",
        "host;touch",
        "host name",
        "host\n",
        "$(whoami)",
    ] {
        let mut h = host();
        h.hostname = hostname.into();
        assert!(shell_plan(&h, "/srv").is_err(), "{hostname}");
    }
    for key in ["-option", "", "key\n", "relative-key"] {
        let mut h = host();
        h.identity_file = Some(key.into());
        assert!(validate_host(&h).is_err());
    }
    let mut h = host();
    h.port = Some(0);
    assert!(validate_host(&h).is_err());
    h = host();
    h.jump_host = Some("-oProxyCommand=evil".into());
    assert!(validate_host(&h).is_err());
    h = host();
    h.username = Some("user;evil".into());
    assert!(validate_host(&h).is_err());
    for path in [
        "",
        "-option",
        "relative",
        "~/repo",
        "/path\nnext",
        "/path\0",
    ] {
        assert!(probe_command(path).is_err(), "{path:?}");
    }
}

#[test]
fn red_identity_file_accepts_windows_tilde_path() {
    let mut h = host();
    h.identity_file = Some(r"~\.ssh\id_ed25519".into());
    assert!(
        validate_host(&h).is_ok(),
        "Expected ~\\.ssh\\id_ed25519 to be accepted by validate_host"
    );
}

#[cfg(unix)]
#[test]
fn remote_shell_probe_canonicalizes_quoted_directory_and_reports_plain_or_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("space ' apostrophe -option");
    std::fs::create_dir(&root).unwrap();
    let command = probe_command(root.to_str().unwrap()).unwrap();
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", &command])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        parse_probe(&output.stdout).unwrap(),
        (
            root.canonicalize().unwrap().to_str().unwrap().into(),
            None,
            None
        )
    );
    assert!(std::process::Command::new("git")
        .arg("init")
        .arg(&root)
        .output()
        .unwrap()
        .status
        .success());
    assert!(std::process::Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/example/test.git"
        ])
        .current_dir(&root)
        .output()
        .unwrap()
        .status
        .success());
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", &command])
        .output()
        .unwrap();
    let (actual, git, remote) = parse_probe(&output.stdout).unwrap();
    assert_eq!(git, Some(actual));
    assert_eq!(
        remote,
        Some("https://github.com/example/test.git".to_string())
    );
}

#[test]
fn malformed_probe_output_cannot_become_a_local_project() {
    for output in [
        b"/local/path".as_slice(),
        b"FERRYX_REMOTE_V1\0relative\0\0",
        b"FERRYX_REMOTE_V1\0/remote\0\0extra",
    ] {
        assert!(parse_probe(output).is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn failed_probe_reports_exit_and_caps_output() {
    let plan = ShellCommandPlan {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "printf 'denied' >&2; exit 7".into()],
    };
    assert_eq!(
        bounded_output(&plan, Duration::from_secs(2))
            .await
            .unwrap_err()
            .code,
        IpcErrorCode::IoError
    );
    let plan = ShellCommandPlan {
        program: "/usr/bin/yes".into(),
        args: vec![],
    };
    assert_eq!(
        bounded_output(&plan, Duration::from_secs(2))
            .await
            .unwrap_err()
            .code,
        IpcErrorCode::IoError
    );
}

#[cfg(unix)]
#[tokio::test]
async fn deadline_terminates_and_reaps_probe() {
    // Time itself is under test. PID ownership is known before starting the deadline.
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("blocked");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let child = tokio::process::Command::new("/bin/sh")
        .args([
            "-c",
            &format!("read line < {}", quote_posix(fifo.to_str().unwrap())),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap().to_string();
    assert_eq!(
        collect_output(child, Duration::from_millis(20), PROBE_OUTPUT_LIMIT)
            .await
            .unwrap_err()
            .code,
        IpcErrorCode::IoError
    );
    let output = std::process::Command::new("ps")
        .args(["-p", &pid, "-o", "pid="])
        .output()
        .unwrap();
    assert!(!output.status.success(), "probe process survived timeout");
}

#[test]
fn shell_plan_with_session_forwards_agent_state_socket_and_exports_env() {
    let plan = shell_plan_with_session(
        &host(),
        "/srv/repo",
        Some("session-123"),
        Some("/tmp/local-agent.sock"),
    )
    .expect("plan");

    let expected_program = crate::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_string());
    assert_eq!(plan.program, expected_program);
    assert!(plan
        .args
        .windows(2)
        .any(|pair| pair == ["-o", "StreamLocalBindUnlink=yes"]));
    assert!(plan.args.windows(2).any(|pair| pair
        == [
            "-R",
            "/tmp/ferryx-agent-session-123.sock:/tmp/local-agent.sock"
        ]));

    let remote_cmd = plan.args.last().unwrap();
    assert!(remote_cmd.contains("export FERRYX_SESSION_ID='session-123'"));
    assert!(remote_cmd.contains("FERRYX_AGENT_STATE_SOCKET='/tmp/ferryx-agent-session-123.sock'"));
    assert!(remote_cmd.contains("cd '/srv/repo'"));
    // crush's herdr reporter reaches the same forwarded socket, unless real herdr already owns it.
    assert!(
        remote_cmd.contains(
            "[ -n \"${HERDR_ENV:-}\" ] || export HERDR_ENV=1 \
         HERDR_SOCKET_PATH='/tmp/ferryx-agent-session-123.sock' HERDR_PANE_ID='session-123';"
        ),
        "{remote_cmd}"
    );
}

#[test]
fn shell_plan_without_a_forwarded_socket_exports_no_herdr_env() {
    let plan =
        shell_plan_with_session(&host(), "/srv/repo", Some("session-123"), None).expect("plan");
    let remote_cmd = plan.args.last().unwrap();
    assert!(!remote_cmd.contains("HERDR_"), "{remote_cmd}");
    assert!(!plan.args.iter().any(|arg| arg == "-R"), "{:?}", plan.args);
}

/// Runs the remote command of a forwarded pane in a local `sh`. The login shell it execs is `sh -l`,
/// whose `~/.profile` (in a tempdir HOME) prints the environment, so the HERDR_ENV conditional is
/// exercised rather than read. A data file, not a fresh executable, so no ETXTBSY race.
#[cfg(unix)]
#[test]
fn forwarded_remote_shell_gets_herdr_env_unless_real_herdr_owns_it() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().to_str().unwrap().to_string();
    std::fs::write(fixture.path().join(".profile"), "env\nexit 0\n").unwrap();
    let plan =
        shell_plan_with_session(&host(), &root, Some("session-123"), Some("/tmp/local.sock"))
            .expect("plan");
    let remote_cmd = plan.args.last().unwrap().clone();
    let env_of = |herdr: Option<(&str, &str)>| {
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", &remote_cmd])
            .env("HOME", fixture.path())
            .env("SHELL", "/bin/sh")
            .env_remove("ENV")
            .stdin(std::process::Stdio::null())
            .env_remove("HERDR_ENV")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PANE_ID");
        if let Some((socket, pane)) = herdr {
            command
                .env("HERDR_ENV", "1")
                .env("HERDR_SOCKET_PATH", socket)
                .env("HERDR_PANE_ID", pane);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };

    let env = env_of(None);
    assert!(env.lines().any(|l| l == "HERDR_ENV=1"), "{env}");
    assert!(
        env.lines()
            .any(|l| l == "HERDR_SOCKET_PATH=/tmp/ferryx-agent-session-123.sock"),
        "{env}"
    );
    assert!(
        env.lines().any(|l| l == "HERDR_PANE_ID=session-123"),
        "{env}"
    );
    assert!(env
        .lines()
        .any(|l| l == "FERRYX_AGENT_STATE_SOCKET=/tmp/ferryx-agent-session-123.sock"));

    let env = env_of(Some(("/run/user/herdr.sock", "herdr-pane-3")));
    assert!(
        env.lines()
            .any(|l| l == "HERDR_SOCKET_PATH=/run/user/herdr.sock"),
        "{env}"
    );
    assert!(
        env.lines().any(|l| l == "HERDR_PANE_ID=herdr-pane-3"),
        "{env}"
    );
}

#[cfg(unix)]
#[test]
fn remote_ssh_shell_exports_terminal_capabilities_unless_already_set() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().to_str().unwrap().to_string();
    std::fs::write(fixture.path().join(".profile"), "env\nexit 0\n").unwrap();
    let plan = shell_plan_with_session(&host(), &root, Some("session-123"), None).expect("plan");
    let remote_cmd = plan.args.last().unwrap().clone();
    let env_of = |overrides: &[(&str, &str)]| {
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", &remote_cmd])
            .env("HOME", fixture.path())
            .env("SHELL", "/bin/sh")
            .env_remove("ENV")
            .stdin(std::process::Stdio::null())
            .env_remove("COLORTERM")
            .env_remove("TERM_PROGRAM")
            .env_remove("PI_IMAGE_PROTOCOL");
        for (key, value) in overrides {
            command.env(*key, *value);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };

    let defaults = env_of(&[]);
    assert!(
        defaults.lines().any(|l| l == "COLORTERM=truecolor"),
        "{defaults}"
    );
    assert!(
        defaults.lines().any(|l| l == "TERM_PROGRAM=ghostty"),
        "{defaults}"
    );
    assert!(
        defaults.lines().any(|l| l == "PI_IMAGE_PROTOCOL=kitty"),
        "{defaults}"
    );

    let preserved = env_of(&[
        ("COLORTERM", "24bit"),
        ("TERM_PROGRAM", "custom-term"),
        ("PI_IMAGE_PROTOCOL", "none"),
    ]);
    assert!(
        preserved.lines().any(|l| l == "COLORTERM=24bit"),
        "{preserved}"
    );
    assert!(
        preserved.lines().any(|l| l == "TERM_PROGRAM=custom-term"),
        "{preserved}"
    );
    assert!(
        preserved.lines().any(|l| l == "PI_IMAGE_PROTOCOL=none"),
        "{preserved}"
    );
}

#[test]
fn ssh_bridge_plan_options_disable_tty_and_enforce_strict_host_keys() {
    let env = crate::runtime::RemoteEnvironment {
        os: None,
        platform: crate::runtime::RemotePlatform::Posix,
        executor: crate::runtime::RemoteExecutor::Sh,
        version: "Linux 6.1".into(),
        home: "/home/user".into(),
        temp: "/tmp".into(),
        git: true,
    };
    let location = crate::helper_setup::HelperLocation {
        executable: "/home/user/.ferryx/bin/ferryx-remote-helper".into(),
        root: "/home/user/.ferryx/helper/host-one".into(),
    };
    let plan = bridge_plan(&host(), &env, &location).expect("bridge_plan");
    let expected_program = crate::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_string());
    assert_eq!(plan.program, expected_program);
    assert!(plan.args.iter().any(|v| v == "-T"));
    assert!(!plan.args.iter().any(|v| v == "-tt"));
    assert!(plan
        .args
        .windows(2)
        .any(|pair| pair == ["-o", "UpdateHostKeys=no"]));
    assert!(plan
        .args
        .windows(2)
        .any(|pair| pair == ["-o", "StrictHostKeyChecking=yes"]));
    assert!(plan
        .args
        .windows(2)
        .any(|pair| pair == ["-o", "BatchMode=yes"]));
    assert!(plan
        .args
        .windows(2)
        .any(|pair| pair == ["-o", "ClearAllForwardings=yes"]));
    let remote_cmd = plan.args.last().unwrap();
    assert!(remote_cmd.contains("bridge --stdio --root"));
}

#[test]
fn ssh_mux_plan_keeps_bridge_options_and_runs_bridge_mux() {
    let posix = crate::runtime::RemoteEnvironment {
        os: None,
        platform: crate::runtime::RemotePlatform::Posix,
        executor: crate::runtime::RemoteExecutor::Sh,
        version: "Linux 6.1".into(),
        home: "/home/user".into(),
        temp: "/tmp".into(),
        git: true,
    };
    let windows = crate::runtime::RemoteEnvironment {
        os: None,
        platform: crate::runtime::RemotePlatform::Windows,
        executor: crate::runtime::RemoteExecutor::Pwsh,
        version: "7.4".into(),
        home: "C:\\Users\\user".into(),
        temp: "C:\\Temp".into(),
        git: true,
    };
    let posix_location = crate::helper_setup::HelperLocation {
        executable: "/home/user/.ferryx/bin/ferryx-remote-helper".into(),
        root: "/home/user/.ferryx/helper/host-one".into(),
    };
    let windows_location = crate::helper_setup::HelperLocation {
        executable: "C:\\Users\\user\\.ferryx\\bin\\ferryx-remote-helper.exe".into(),
        root: "C:\\Users\\user\\.ferryx\\helper\\host-one".into(),
    };
    for (env, location) in [(&posix, &posix_location), (&windows, &windows_location)] {
        let stdio = bridge_plan(&host(), env, location).expect("bridge_plan");
        let mux = mux_plan(&host(), env, location).expect("mux_plan");
        assert_eq!(mux.program, stdio.program);
        let (mux_command, stdio_command) = (mux.args.last().unwrap(), stdio.args.last().unwrap());
        assert_eq!(
            mux.args[..mux.args.len() - 1],
            stdio.args[..stdio.args.len() - 1],
            "the shared transport uses the same ssh options as a bridge"
        );
        let (mux_text, stdio_text) = (decoded_remote(mux_command), decoded_remote(stdio_command));
        assert!(mux_text.contains("bridge --mux --root"), "{mux_text}");
        assert!(!mux_text.contains("--stdio"), "{mux_text}");
        assert_eq!(mux_text.replace("--mux", "--stdio"), stdio_text);
    }
}

/// The remote command as the remote shell sees it: PowerShell commands travel UTF-16LE base64.
fn decoded_remote(command: &str) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    if !command.contains("-EncodedCommand ") {
        return command.to_string();
    }
    let bytes = STANDARD
        .decode(command.rsplit_once(' ').unwrap().1)
        .unwrap();
    let utf16: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let mut script = String::from_utf16(&utf16).unwrap();
    // Paths and arguments inside the script are themselves base64 literals.
    let marker = "FromBase64String('";
    while let Some(start) = script.find(marker) {
        let body = start + marker.len();
        let end = body + script[body..].find('\'').unwrap();
        let decoded = String::from_utf8(STANDARD.decode(&script[body..end]).unwrap()).unwrap();
        script.replace_range(start..end + 1, &decoded);
    }
    script
}

#[cfg(windows)]
#[tokio::test]
async fn p10_windows_bridge_preserves_native_argv() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("argv recorder.exe");
    let source = r#"using System;
public class Recorder {
    public static void Main(string[] args) {
        foreach (string arg in args)
            Console.WriteLine(Convert.ToBase64String(System.Text.Encoding.UTF8.GetBytes(arg)));
    }
}"#;
    let compile = format!(
        "Add-Type -TypeDefinition {} -Language CSharp -OutputAssembly {} -OutputType ConsoleApplication",
        crate::runtime::powershell_data(source),
        crate::runtime::powershell_data(exe.to_str().unwrap()),
    );
    let powershell = |script: String| ShellCommandPlan {
        program: "powershell.exe".into(),
        args: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script,
        ],
    };
    bounded_output(&powershell(compile), Duration::from_secs(30))
        .await
        .unwrap();
    assert!(exe.is_file());
    let env = crate::runtime::RemoteEnvironment {
        os: None,
        platform: crate::runtime::RemotePlatform::Windows,
        executor: crate::runtime::RemoteExecutor::Powershell,
        version: "fixture".into(),
        home: dir.path().display().to_string(),
        temp: dir.path().display().to_string(),
        git: false,
    };
    for root in [
        r"C:\Users\QA Person\项目\.ferryx\helper\h",
        r"C:\Users\QA Person\项目\",
    ] {
        let location = crate::helper_setup::HelperLocation {
            executable: exe.to_str().unwrap().into(),
            root: root.into(),
        };
        let output = bounded_output(
            &powershell(bridge_command(&env, &location)),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let actual: Vec<String> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| {
                String::from_utf8(
                    base64::engine::general_purpose::STANDARD
                        .decode(line)
                        .unwrap(),
                )
                .unwrap()
            })
            .collect();
        assert_eq!(actual, vec!["bridge", "--stdio", "--root", root]);
    }
}

#[test]
fn windows_bridge_command_pwsh_leaves_root_standard() {
    let env_pwsh = crate::runtime::RemoteEnvironment {
        os: None,
        platform: crate::runtime::RemotePlatform::Windows,
        executor: crate::runtime::RemoteExecutor::Pwsh,
        version: "fixture".into(),
        home: r"C:\Users\QA Person".into(),
        temp: r"C:\Temp".into(),
        git: false,
    };
    let root = r"C:\Users\QA Person\项目\";
    let location = crate::helper_setup::HelperLocation {
        executable: r"C:\bin\helper.exe".into(),
        root: root.into(),
    };
    let cmd_pwsh = bridge_command(&env_pwsh, &location);
    let expected_data = crate::runtime::powershell_data(root);
    assert!(
        cmd_pwsh.ends_with(&expected_data),
        "pwsh must use standard unescaped root via powershell_data"
    );

    let env_ps = crate::runtime::RemoteEnvironment {
        os: None,
        platform: crate::runtime::RemotePlatform::Windows,
        executor: crate::runtime::RemoteExecutor::Powershell,
        version: "fixture".into(),
        home: r"C:\Users\QA Person".into(),
        temp: r"C:\Temp".into(),
        git: false,
    };
    let cmd_ps = bridge_command(&env_ps, &location);
    assert_ne!(
        cmd_ps, cmd_pwsh,
        "legacy powershell 5.1 must escape trailing backslash while pwsh does not"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn p10_windows_bridge_pwsh_preserves_native_argv() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("argv recorder pwsh.exe");
    let source = r#"using System;
public class Recorder {
    public static void Main(string[] args) {
        foreach (string arg in args)
            Console.WriteLine(Convert.ToBase64String(System.Text.Encoding.UTF8.GetBytes(arg)));
    }
}"#;
    let compile = format!(
        "Add-Type -TypeDefinition {} -Language CSharp -OutputAssembly {} -OutputType ConsoleApplication",
        crate::runtime::powershell_data(source),
        crate::runtime::powershell_data(exe.to_str().unwrap()),
    );
    // Compile via WindowsPowerShell 5.1 (.NET Framework supports Add-Type -OutputType ConsoleApplication)
    let powershell = |script: String| ShellCommandPlan {
        program: "powershell.exe".into(),
        args: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script,
        ],
    };
    bounded_output(&powershell(compile), Duration::from_secs(30))
        .await
        .unwrap();
    assert!(exe.is_file());
    let pwsh = |script: String| ShellCommandPlan {
        program: "pwsh.exe".into(),
        args: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script,
        ],
    };
    let env = crate::runtime::RemoteEnvironment {
        os: None,
        platform: crate::runtime::RemotePlatform::Windows,
        executor: crate::runtime::RemoteExecutor::Pwsh,
        version: "fixture".into(),
        home: dir.path().display().to_string(),
        temp: dir.path().display().to_string(),
        git: false,
    };
    for root in [
        r"C:\Users\QA Person\项目\.ferryx\helper\h",
        r"C:\Users\QA Person\项目\",
    ] {
        let location = crate::helper_setup::HelperLocation {
            executable: exe.to_str().unwrap().into(),
            root: root.into(),
        };
        let output = bounded_output(
            &pwsh(bridge_command(&env, &location)),
            Duration::from_secs(10),
        )
        .await
        .expect("pwsh.exe execution must succeed on Windows host");
        let actual: Vec<String> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| {
                String::from_utf8(
                    base64::engine::general_purpose::STANDARD
                        .decode(line)
                        .unwrap(),
                )
                .unwrap()
            })
            .collect();
        assert_eq!(actual, vec!["bridge", "--stdio", "--root", root]);
    }
}

#[test]
fn ssh_bridge_plan_windows_uses_raw_child_stdio_forwarding() {
    let env = crate::runtime::RemoteEnvironment {
        os: None,
        platform: crate::runtime::RemotePlatform::Windows,
        executor: crate::runtime::RemoteExecutor::Powershell,
        version: "Windows 10.0.19045".into(),
        home: "C:\\Users\\user".into(),
        temp: "C:\\Temp".into(),
        git: true,
    };
    let location = crate::helper_setup::HelperLocation {
        executable: "C:\\Users\\user\\.ferryx\\bin\\ferryx-remote-helper.exe".into(),
        root: "C:\\Users\\user\\.ferryx\\helper\\host-win".into(),
    };
    let plan = bridge_plan(&host(), &env, &location).expect("bridge_plan");
    let expected_program = crate::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_string());
    assert_eq!(plan.program, expected_program);
    assert!(plan.args.iter().any(|v| v == "-T"));
    assert!(plan
        .args
        .windows(2)
        .any(|pair| pair == ["-o", "UpdateHostKeys=no"]));
    assert!(plan
        .args
        .windows(2)
        .any(|pair| pair == ["-o", "StrictHostKeyChecking=yes"]));
    let remote_cmd = plan.args.last().unwrap();
    assert_eq!(
        remote_cmd,
        &windows_bridge_command(&env, &location).unwrap()
    );
    assert!(remote_cmd
        .starts_with("powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand "));
}

#[test]
fn windows_bridge_command_quotes_spaces_and_metachars() {
    let location = crate::helper_setup::HelperLocation {
        executable: r"C:\Program Files\Ferryx Helper\bin\helper.exe".into(),
        root: r"C:\Users\QA Person\项目 & workdir\".into(),
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let env = crate::runtime::RemoteEnvironment {
        os: None,
        platform: crate::runtime::RemotePlatform::Windows,
        executor: crate::runtime::RemoteExecutor::Pwsh,
        version: "fixture".into(),
        home: r"C:\Users\QA Person".into(),
        temp: r"C:\Temp".into(),
        git: false,
    };
    let cmd = windows_bridge_command(&env, &location).expect("windows_bridge_command");
    assert!(cmd.starts_with("pwsh -NoLogo -NoProfile -NonInteractive -EncodedCommand "));
    let encoded = cmd.rsplit_once(' ').unwrap().1;
    let bytes = STANDARD.decode(encoded).unwrap();
    let utf16: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let script = String::from_utf16(&utf16).unwrap();
    assert!(script.contains(&crate::runtime::powershell_data(&location.executable)));
    let arguments = format!(
        "bridge --stdio --root {}",
        quote_windows_cmd_arg(&location.root)
    );
    assert!(script.contains(&crate::runtime::powershell_data(&arguments)));
}

#[cfg(unix)]
#[tokio::test]
async fn failed_probe_distinguishes_non_utf8_and_empty_stderr() {
    // POSIX printf requires octal escapes; hex escapes are printed literally by dash.
    let plan = ShellCommandPlan {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "printf '\\377\\376\\375' >&2; exit 1".into()],
    };
    let err = bounded_output(&plan, Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(
        err.message.contains("contained non-UTF-8 data"),
        "got: {}",
        err.message
    );

    // Empty stderr
    let plan_empty = ShellCommandPlan {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "exit 1".into()],
    };
    let err_empty = bounded_output(&plan_empty, Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(
        err_empty.message.contains("was empty"),
        "got: {}",
        err_empty.message
    );
}

#[test]
fn jump_host_rejects_an_option_after_the_user_prefix() {
    for jump in [
        "a@-Ffoo",
        "a@-Elog",
        "-oProxyCommand=x",
        "a@-oProxyCommand=x",
        // Bracketed forms are IPv6 literals, so a stray bracket in a hostname is malformed
        // rather than something ssh could resolve.
        "bastion]",
        "ba[stion",
        "a[b:22",
        "x]:22",
        "[not-an-ip]",
        "[::::]",
        "[]:22",
    ] {
        assert!(
            super::validate_jump_host(jump).is_err(),
            "{jump} must be rejected: after the user prefix it is an ssh option, not a host"
        );
    }
    for jump in [
        "a@bastion.example.com",
        "bastion.example.com:2222",
        "a@bastion:22,b@two",
    ] {
        assert!(
            super::validate_jump_host(jump).is_ok(),
            "{jump} must stay usable"
        );
    }
}
