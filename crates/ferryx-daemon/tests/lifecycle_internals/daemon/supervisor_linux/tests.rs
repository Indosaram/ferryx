use super::*;
use std::collections::HashMap;

fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    pairs
        .iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect()
}

fn render(exe: &str) -> String {
    render_unit(Path::new(exe), &[]).unwrap()
}

/// The successor of an isolated daemon runs in that daemon's HOME, not the account's (the QA
/// successor that got the real HOME rebound the user's hub control socket).
#[test]
fn a_qa_named_unit_keeps_its_own_home_when_it_differs_from_the_accounts() {
    let qa = vars(&[
        ("FERRYX_DAEMON_SUPERVISOR_NAME", "ferryx-qa-r1"),
        ("HOME", "/qa/home"),
    ]);
    let account = Path::new("/home/u");
    let forwarded: HashMap<String, String> = forwarded_env_for(&qa, account).into_iter().collect();
    assert_eq!(forwarded.get("HOME").map(String::as_str), Some("/qa/home"));
    let same: HashMap<String, String> = forwarded_env_for(&qa, Path::new("/qa/home"))
        .into_iter()
        .collect();
    assert!(!same.contains_key("HOME"), "{same:?}");
    let plain = vars(&[("HOME", "/qa/home")]);
    assert!(forwarded_env_for(&plain, account).is_empty());
}

fn service_lines(unit: &str) -> Vec<&str> {
    unit.lines().map(str::trim).collect()
}

#[test]
fn unit_restarts_only_on_failure() {
    let unit = render("/opt/ferryx/ferryx");
    let lines = service_lines(&unit);
    assert!(lines.contains(&"Restart=on-failure"), "{unit}");
    assert!(lines.contains(&"RestartSec=1"), "{unit}");
    assert!(lines.contains(&"Type=notify"), "{unit}");
    assert!(lines.contains(&"NotifyAccess=all"), "{unit}");
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("Restart"))
            .count(),
        2,
        "no other restart policy (always, RestartForceExitStatus) may restart an exit 0: {unit}"
    );
    assert!(!unit.contains("SuccessExitStatus"), "{unit}");
    assert!(lines.contains(&"LimitNOFILE=4096"), "{unit}");
    assert!(lines.contains(&"WantedBy=default.target"), "{unit}");
}

#[test]
fn unit_uses_killmode_process() {
    let unit = render("/opt/ferryx/ferryx");
    let kill_modes: Vec<&str> = service_lines(&unit)
        .into_iter()
        .filter(|line| line.starts_with("KillMode="))
        .collect();
    assert_eq!(kill_modes, ["KillMode=process"], "{unit}");
}

#[test]
fn unit_prefers_appimage_path() {
    let mounted = Path::new("/tmp/.mount_FerryxAbC/usr/bin/ferryx");
    let appimage = OsStr::new("/home/u/Apps/Ferryx.AppImage");
    let exe = daemon_executable(Some(appimage), mounted);
    assert_eq!(exe, Path::new("/home/u/Apps/Ferryx.AppImage"));
    let unit = render_unit(&exe, &[]).unwrap();
    assert!(
        unit.contains("ExecStart=\"/home/u/Apps/Ferryx.AppImage\" --daemon\n"),
        "{unit}"
    );
    assert!(!unit.contains(".mount_"), "{unit}");
    assert_eq!(daemon_executable(Some(OsStr::new("")), mounted), mounted);
    assert_eq!(daemon_executable(None, mounted), mounted);
    let odd = render("/home/u/100%/$HOME/fer\"ryx");
    assert!(
        odd.contains("ExecStart=\"/home/u/100%%/$$HOME/fer\\\"ryx\" --daemon\n"),
        "specifiers, variables and quotes must be escaped: {odd}"
    );
}

#[test]
fn unit_forwards_only_ferryx_and_locale_env() {
    let env = vars(&[
        ("PATH", "/usr/bin"),
        ("HOME", "/home/u"),
        ("NOTIFY_SOCKET", "/run/user/1000/systemd/notify"),
        ("DISPLAY", ":0"),
        ("APPIMAGE", "/home/u/Ferryx.AppImage"),
        ("LC_ALL", "ko_KR.UTF-8"),
        ("LANG", "en_US.UTF-8"),
        ("LANGUAGE", "ko"),
        ("FERRYX_DATA_DIR", "/tmp/qa 100%"),
        ("FERRYX_DAEMON_SUCCESSOR", "1"),
        ("FERRYX_EMPTY", ""),
        ("FERRYX_MULTILINE", "a\nb"),
    ]);
    let forwarded: HashMap<String, String> = forwarded_env(&env).into_iter().collect();
    let mut keys: Vec<&str> = forwarded.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["FERRYX_DATA_DIR", "LANG", "LANGUAGE", "LC_ALL"]);
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &env).unwrap();
    let environment: Vec<&str> = unit
        .lines()
        .filter(|line| line.starts_with("Environment="))
        .collect();
    assert_eq!(
        environment,
        [
            "Environment=\"FERRYX_DATA_DIR=/tmp/qa 100%%\"",
            "Environment=\"LANG=en_US.UTF-8\"",
            "Environment=\"LANGUAGE=ko\"",
            "Environment=\"LC_ALL=ko_KR.UTF-8\"",
        ]
    );
    let mut reversed = env.clone();
    reversed.reverse();
    assert_eq!(
        render_unit(Path::new("/opt/ferryx/ferryx"), &reversed).unwrap(),
        unit,
        "environment order must not change the rendered unit"
    );
}

#[test]
fn qa_barrier_env_reaches_only_a_qa_named_unit() {
    let plain = vars(&[
        ("FERRYX_DATA_DIR", "/qa"),
        ("FERRYX_QA_BARRIER_DIR", "/qa/b"),
        ("FERRYX_QA_RUN_ID", "r1"),
    ]);
    let keys: Vec<String> = forwarded_env(&plain)
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(keys, ["FERRYX_DATA_DIR"], "no QA name, no barrier env");
    let qa = vars(&[
        ("FERRYX_DATA_DIR", "/qa"),
        ("FERRYX_DAEMON_SUPERVISOR_NAME", "ferryx-qa-r1"),
        ("FERRYX_QA_BARRIER_DIR", "/qa/b"),
        ("FERRYX_QA_FAULT", "kill-adopted"),
        ("FERRYX_QA_RUN_ID", "r1"),
    ]);
    let keys: Vec<String> = forwarded_env(&qa).into_iter().map(|(key, _)| key).collect();
    if cfg!(feature = "local-split-qa") {
        assert_eq!(
            keys,
            [
                "FERRYX_DAEMON_SUPERVISOR_NAME",
                "FERRYX_DATA_DIR",
                "FERRYX_QA_BARRIER_DIR",
                "FERRYX_QA_FAULT",
                "FERRYX_QA_RUN_ID"
            ]
        );
    } else {
        assert_eq!(keys, ["FERRYX_DAEMON_SUPERVISOR_NAME", "FERRYX_DATA_DIR"]);
    }
    // The rendered unit is what systemd hands the daemon: the barrier env is an Environment=
    // line of a QA-named unit only.
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &qa).unwrap();
    let line = "Environment=\"FERRYX_QA_BARRIER_DIR=/qa/b\"\n";
    assert_eq!(
        unit.contains(line),
        cfg!(feature = "local-split-qa"),
        "{unit}"
    );
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &plain).unwrap();
    assert!(!unit.contains("FERRYX_QA_"), "{unit}");
}

/// T12 Q08 (run-9a5db442): the daemon of a QA-named unit runs in an isolated runtime, so it
/// may manage (and start a handover candidate's) unit only when it sees the QA name itself.
/// The name reaches a QA-named unit on every build, and a plain unit never gets one.
#[test]
fn qa_unit_carries_its_supervisor_name_so_its_daemon_can_start_a_successor() {
    let qa = vars(&[
        ("FERRYX_DATA_DIR", "/qa"),
        ("FERRYX_DAEMON_SUPERVISOR_NAME", "ferryx-qa-r1"),
    ]);
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &qa).unwrap();
    assert!(
        unit.contains("Environment=\"FERRYX_DAEMON_SUPERVISOR_NAME=ferryx-qa-r1\"\n"),
        "{unit}"
    );
    // What the unit's daemon then sees: Environment= lines are its whole FERRYX_* env.
    let daemon_env: Vec<(OsString, OsString)> = forwarded_env(&qa)
        .into_iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect();
    let lookup = |key: &str| {
        daemon_env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    assert!(
        crate::daemon::supervisor::non_empty(
            &lookup,
            crate::daemon::supervisor::SUPERVISOR_NAME_ENV
        )
        .is_some(),
        "the unit's daemon must see its QA name: {unit}"
    );
    let plain = vars(&[
        ("FERRYX_DATA_DIR", "/qa"),
        ("FERRYX_DAEMON_SUPERVISOR_NAME", ""),
    ]);
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &plain).unwrap();
    assert!(!unit.contains("FERRYX_DAEMON_SUPERVISOR_NAME"), "{unit}");
}

/// Q11: the QA daemon's ssh must trust the private sshd's pinned key, so a QA-named unit of a
/// `local-split-qa` build carries FERRYX_QA_SSH_KNOWN_HOSTS; a plain unit or a production build
/// never does.
#[test]
fn qa_ssh_known_hosts_reaches_only_a_qa_named_unit_of_a_qa_build() {
    let pin = ("FERRYX_QA_SSH_KNOWN_HOSTS", "/qa/sshd/known_hosts");
    let plain = vars(&[("FERRYX_DATA_DIR", "/qa"), pin]);
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &plain).unwrap();
    assert!(!unit.contains("FERRYX_QA_SSH_KNOWN_HOSTS"), "{unit}");
    let qa = vars(&[
        ("FERRYX_DATA_DIR", "/qa"),
        ("FERRYX_DAEMON_SUPERVISOR_NAME", "ferryx-qa-r1"),
        pin,
    ]);
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &qa).unwrap();
    let line = "Environment=\"FERRYX_QA_SSH_KNOWN_HOSTS=/qa/sshd/known_hosts\"\n";
    assert_eq!(
        unit.contains(line),
        cfg!(feature = "local-split-qa"),
        "{unit}"
    );
}

#[test]
fn unit_never_forwards_agent_state_token() {
    let env = vars(&[
        ("FERRYX_DATA_DIR", "/home/u/.ferryx-qa"),
        ("FERRYX_AGENT_STATE_TOKEN", "secret-token-value"),
        ("FERRYX_AGENT_STATE_PORT", "43210"),
        ("FERRYX_SESSION_ID", "pty-session-1234"),
        ("FERRYX_PTY_INCARNATION", "7"),
        ("FERRYX_MACHINE_TOKEN", "machine-secret"),
    ]);
    let keys: Vec<String> = forwarded_env(&env)
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(keys, ["FERRYX_DATA_DIR"]);
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &env).unwrap();
    assert!(
        unit.contains("Environment=\"FERRYX_DATA_DIR=/home/u/.ferryx-qa\"\n"),
        "{unit}"
    );
    for leaked in [
        "FERRYX_AGENT_STATE_TOKEN",
        "secret-token-value",
        "FERRYX_SESSION_ID",
        "pty-session-1234",
        "FERRYX_MACHINE_TOKEN",
    ] {
        assert!(
            !unit.contains(leaked),
            "{leaked} leaked into the unit: {unit}"
        );
    }
}

#[test]
fn unit_path_respects_xdg_config_home() {
    let home = Some(OsStr::new("/home/u"));
    assert_eq!(
        unit_path(Some(OsStr::new("/srv/cfg")), home, "ferryx-daemon"),
        Some(PathBuf::from("/srv/cfg/systemd/user/ferryx-daemon.service"))
    );
    assert_eq!(
        unit_path(None, home, "ferryx-daemon"),
        Some(PathBuf::from(
            "/home/u/.config/systemd/user/ferryx-daemon.service"
        ))
    );
    assert_eq!(
        unit_path(Some(OsStr::new("relative/cfg")), home, "ferryx-daemon"),
        Some(PathBuf::from(
            "/home/u/.config/systemd/user/ferryx-daemon.service"
        )),
        "a relative XDG_CONFIG_HOME is ignored"
    );
    assert_eq!(unit_path(None, None, "ferryx-daemon"), None);
    assert_eq!(unit_name(None).unwrap(), "ferryx-daemon");
    assert_eq!(
        unit_name(Some(OsStr::new("ferryx-daemon-qa.service"))).unwrap(),
        "ferryx-daemon-qa"
    );
    assert!(unit_name(Some(OsStr::new("../escape"))).is_err());
}

#[test]
fn allow_insecure_relay_is_forwarded() {
    let env = vars(&[
        ("FERRYX_RELAY_URL", "ws://relay.test:8080"),
        ("FERRYX_ALLOW_INSECURE_RELAY", "1"),
    ]);
    let keys: Vec<String> = forwarded_env(&env)
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(keys, ["FERRYX_ALLOW_INSECURE_RELAY", "FERRYX_RELAY_URL"]);
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &env).unwrap();
    let environment: Vec<&str> = unit
        .lines()
        .filter(|line| line.starts_with("Environment="))
        .collect();
    assert_eq!(
        environment,
        [
            "Environment=\"FERRYX_ALLOW_INSECURE_RELAY=1\"",
            "Environment=\"FERRYX_RELAY_URL=ws://relay.test:8080\"",
        ]
    );
}

#[test]
fn allow_insecure_direct_and_lan_are_forwarded_only_when_set() {
    let exe = Path::new("/opt/ferryx/ferryx");
    let env = vars(&[
        ("FERRYX_ALLOW_INSECURE_LAN", "1"),
        ("FERRYX_ALLOW_INSECURE_DIRECT", "1"),
    ]);
    let keys: Vec<String> = forwarded_env(&env)
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(
        keys,
        ["FERRYX_ALLOW_INSECURE_DIRECT", "FERRYX_ALLOW_INSECURE_LAN"]
    );
    let unit = render_unit(exe, &env).unwrap();
    let environment: Vec<&str> = unit
        .lines()
        .filter(|line| line.starts_with("Environment="))
        .collect();
    assert_eq!(
        environment,
        [
            "Environment=\"FERRYX_ALLOW_INSECURE_DIRECT=1\"",
            "Environment=\"FERRYX_ALLOW_INSECURE_LAN=1\"",
        ]
    );

    let unset = render_unit(exe, &vars(&[("FERRYX_DATA_DIR", "/home/u/.ferryx")])).unwrap();
    assert!(!unset.contains("FERRYX_ALLOW_INSECURE_DIRECT"), "{unset}");
    assert!(!unset.contains("FERRYX_ALLOW_INSECURE_LAN"), "{unset}");
}

#[test]
fn machine_token_never_rendered_into_unit() {
    let base = vars(&[("FERRYX_DATA_DIR", "/home/u/.ferryx")]);
    let mut with_token = base.clone();
    with_token.push((
        OsString::from("FERRYX_MACHINE_TOKEN"),
        OsString::from("mt-super-secret-value"),
    ));
    let exe = Path::new("/opt/ferryx/ferryx");
    let unit = render_unit(exe, &with_token).unwrap();
    assert!(!unit.contains("FERRYX_MACHINE_TOKEN"), "{unit}");
    assert!(!unit.contains("mt-super-secret-value"), "{unit}");
    assert!(
        service_lines(&unit).contains(&"EnvironmentFile=-%t/ferryx/%N.env"),
        "the unit must read secrets from the optional runtime env file: {unit}"
    );
    assert_eq!(
        render_unit(exe, &base).unwrap(),
        unit,
        "a secret appearing or changing must not rewrite the unit"
    );
    let secret_keys: Vec<String> = secret_env(&with_token)
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(secret_keys, ["FERRYX_MACHINE_TOKEN"]);
    let agent = vars(&[("FERRYX_AGENT_STATE_TOKEN", "per-session")]);
    assert!(
        secret_env(&agent).is_empty(),
        "per-session tokens are not daemon secrets"
    );
}

/// RequestUpgrade starts the successor from this unit. `FERRYX_HUB=on` and hub paths have to
/// arrive with it; a hub token uses the runtime env file, not the unit on disk.
#[test]
fn unit_forwards_hub_env_and_keeps_hub_tokens_out_of_the_unit() {
    let env = vars(&[
        ("FERRYX_DATA_DIR", "/home/u/.ferryx"),
        ("FERRYX_HUB", "on"),
        ("FERRYX_HUB_DB", "/home/u/.ferryx/hub/hub.sqlite"),
        ("FERRYX_HUB_WORKSPACE", "slk"),
        ("FERRYX_HUB_TRACKER_TOKEN", "tracker-secret"),
        ("FERRYX_SESSION_ID", "nope"),
    ]);
    let keys: Vec<String> = forwarded_env(&env)
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(
        keys,
        [
            "FERRYX_DATA_DIR",
            "FERRYX_HUB",
            "FERRYX_HUB_DB",
            "FERRYX_HUB_WORKSPACE",
        ]
    );
    let unit = render_unit(Path::new("/opt/ferryx/ferryx"), &env).unwrap();
    assert!(unit.contains("Environment=\"FERRYX_HUB=on\"\n"), "{unit}");
    assert!(
        unit.contains("Environment=\"FERRYX_HUB_DB=/home/u/.ferryx/hub/hub.sqlite\"\n"),
        "{unit}"
    );
    assert!(
        unit.contains("Environment=\"FERRYX_HUB_WORKSPACE=slk\"\n"),
        "{unit}"
    );
    assert!(!unit.contains("FERRYX_HUB_TRACKER_TOKEN"), "{unit}");
    assert!(!unit.contains("tracker-secret"), "{unit}");
    assert!(!unit.contains("FERRYX_SESSION_ID"), "{unit}");
    let secret_keys: Vec<String> = secret_env(&env).into_iter().map(|(key, _)| key).collect();
    assert_eq!(secret_keys, ["FERRYX_HUB_TRACKER_TOKEN"]);
}

#[test]
fn secret_env_file_renders_0600_under_runtime_dir() {
    assert_eq!(
        secret_env_path(Some(OsStr::new("/run/user/1000")), "ferryx-daemon"),
        Some(PathBuf::from("/run/user/1000/ferryx/ferryx-daemon.env"))
    );
    assert_eq!(secret_env_path(None, "ferryx-daemon"), None);
    assert_eq!(secret_env_path(Some(OsStr::new("")), "ferryx-daemon"), None);
    assert_eq!(
        secret_env_path(Some(OsStr::new("run/user/1000")), "ferryx-daemon"),
        None,
        "a relative runtime dir must not fall back to a persistent path"
    );

    let env = vars(&[
        ("FERRYX_DATA_DIR", "/home/u/.ferryx"),
        ("FERRYX_MACHINE_TOKEN", "a$b\"c\\d`e"),
    ]);
    let content = render_secret_env(&env).unwrap();
    assert_eq!(
        content,
        "# Managed by Ferryx: daemon secrets for supervisor restarts.\n\
             FERRYX_MACHINE_TOKEN=\"a\\$b\\\"c\\\\d\\`e\"\n"
    );
    assert!(!content.contains("FERRYX_DATA_DIR"), "{content}");

    let runtime = tempfile::tempdir().unwrap();
    let path = secret_env_path(Some(runtime.path().as_os_str()), "ferryx-daemon").unwrap();
    assert!(write_secret_env(Some(&content), &path).unwrap());
    assert_eq!(fs::read_to_string(&path).unwrap(), content);
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "secret env file mode {mode:o}");
    let dir_mode = fs::metadata(path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "secret env dir mode {dir_mode:o}");
    let entries: Vec<OsString> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        entries,
        [OsString::from("ferryx-daemon.env")],
        "no temp file left behind"
    );

    let without = vars(&[("FERRYX_DATA_DIR", "/home/u/.ferryx")]);
    assert_eq!(render_secret_env(&without), None);
    assert!(write_secret_env(render_secret_env(&without).as_deref(), &path).unwrap());
    assert!(
        !path.exists(),
        "a secret that went away must remove the file"
    );
    assert!(
        !write_secret_env(None, &path).unwrap(),
        "removing a missing file is a no-op"
    );
}

#[test]
fn unchanged_secret_env_is_not_rewritten() {
    use std::os::unix::fs::MetadataExt as _;
    let runtime = tempfile::tempdir().unwrap();
    let path = secret_env_path(Some(runtime.path().as_os_str()), "ferryx-daemon").unwrap();
    let content = render_secret_env(&vars(&[("FERRYX_MACHINE_TOKEN", "mt-1")])).unwrap();
    assert!(write_secret_env(Some(&content), &path).unwrap());
    let inode = fs::metadata(&path).unwrap().ino();
    assert!(
        !write_secret_env(Some(&content), &path).unwrap(),
        "an unchanged secret env must not be rewritten"
    );
    assert_eq!(
        fs::metadata(&path).unwrap().ino(),
        inode,
        "the file was replaced"
    );

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        write_secret_env(Some(&content), &path).unwrap(),
        "a widened mode must be repaired"
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let next = render_secret_env(&vars(&[("FERRYX_MACHINE_TOKEN", "mt-2")])).unwrap();
    assert!(write_secret_env(Some(&next), &path).unwrap());
    assert_eq!(fs::read_to_string(&path).unwrap(), next);
}

#[test]
fn write_reports_only_real_rewrites() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cfg/systemd/user/ferryx-daemon.service");
    let unit = render("/opt/ferryx/ferryx");
    assert!(write_unit(&unit, &path).unwrap());
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    assert!(
        !write_unit(&unit, &path).unwrap(),
        "an unchanged unit must not be rewritten on every GUI start"
    );
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
    let next = render("/opt/ferryx/ferryx-next");
    assert!(write_unit(&next, &path).unwrap());
    assert_eq!(fs::read_to_string(&path).unwrap(), next);
}

#[test]
fn unavailable_systemctl_falls_back() {
    let probe = |paths: &'static [&'static str]| {
        move |path: &Path| paths.iter().any(|known| Path::new(known) == path)
    };
    let env_of = |pairs: Vec<(&'static str, &'static str)>| {
        move |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(v))
        }
    };
    const HEALTHY: [&str; 3] = [
        "/run/systemd/system",
        "/usr/bin/systemctl",
        "/run/user/1000/systemd/private",
    ];
    let healthy_env = env_of(vec![("PATH", "/usr/local/bin:/usr/bin")]);
    assert_eq!(
        unavailable_reason(&healthy_env, &probe(&HEALTHY), 1000),
        None
    );

    let no_systemctl = env_of(vec![("PATH", "/opt/empty")]);
    assert_eq!(
        unavailable_reason(&no_systemctl, &probe(&HEALTHY), 1000).as_deref(),
        Some("systemctl is not on PATH")
    );
    let wsl = env_of(vec![("PATH", "/usr/bin"), ("WSL_DISTRO_NAME", "Ubuntu")]);
    assert!(unavailable_reason(&wsl, &probe(&HEALTHY), 1000).is_some());
    let container = env_of(vec![("PATH", "/usr/bin"), ("container", "podman")]);
    assert!(unavailable_reason(&container, &probe(&HEALTHY), 1000).is_some());
    const NO_INIT: [&str; 2] = ["/usr/bin/systemctl", "/run/user/1000/systemd/private"];
    assert_eq!(
        unavailable_reason(&healthy_env, &probe(&NO_INIT), 1000).as_deref(),
        Some("systemd is not the init system")
    );
    const NO_USER_BUS: [&str; 2] = ["/run/systemd/system", "/usr/bin/systemctl"];
    assert!(unavailable_reason(&healthy_env, &probe(&NO_USER_BUS), 1000)
        .is_some_and(|reason| reason.contains("no systemd user manager")));
    let custom_runtime = env_of(vec![
        ("PATH", "/usr/bin"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
    ]);
    assert_eq!(
        unavailable_reason(&custom_runtime, &probe(&HEALTHY), 1000),
        None
    );
}

#[test]
fn sd_notify_formats_mainpid_and_ready() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("notify");
    let receiver = UnixDatagram::bind(&socket_path).unwrap();
    receiver
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut buffer = [0u8; 256];

    send_notify(socket_path.as_os_str(), &main_pid_message(4242)).unwrap();
    let read = receiver.recv(&mut buffer).unwrap();
    assert_eq!(&buffer[..read], b"MAINPID=4242\nREADY=1");

    send_notify(socket_path.as_os_str(), READY).unwrap();
    let read = receiver.recv(&mut buffer).unwrap();
    assert_eq!(&buffer[..read], b"READY=1");
}

/// Records every `systemctl --user` call; `show` answers from `states` (a missing unit is an
/// error, like a user manager that cannot be queried).
struct FakeSystemctl {
    states: HashMap<String, &'static str>,
    calls: std::cell::RefCell<Vec<Vec<String>>>,
}

impl FakeSystemctl {
    fn with_states(states: &[(&str, &'static str)]) -> Self {
        Self {
            states: states
                .iter()
                .map(|(unit, state)| (format!("{unit}.service"), *state))
                .collect(),
            calls: Default::default(),
        }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.borrow().clone()
    }

    /// Every call that is not a read-only `show`.
    fn mutations(&self) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|call| call.first().map(String::as_str) != Some("show"))
            .collect()
    }
}

impl Systemctl for FakeSystemctl {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        self.calls
            .borrow_mut()
            .push(args.iter().map(|arg| arg.to_string()).collect());
        if args.first() == Some(&"show") {
            let unit = args.last().unwrap();
            return self
                .states
                .get(*unit)
                .map(|state| state.to_string())
                .ok_or_else(|| format!("no state for {unit}"));
        }
        Ok(String::new())
    }
}

const KEY: &str = "2026.1013.2-0a1b2c3d";
const OLDER_KEY: &str = "2026.1012.1-ffee0011";
const STAGED: &str = "/home/u/.local/share/ferryx/daemon-runtime/2026.1013.2-0a1b2c3d/ferryx";

fn call(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

#[test]
fn generation_unit_runs_the_staged_executable() {
    let name = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    assert_eq!(name, "ferryx-daemon-2026.1013.2-0a1b2c3d");
    assert_eq!(
        generation_unit_name("ferryx-daemon-qa", KEY).unwrap(),
        "ferryx-daemon-qa-2026.1013.2-0a1b2c3d",
        "a QA base keeps its own prefix"
    );
    let unit = render(STAGED);
    assert!(
        unit.contains(&format!("ExecStart=\"{STAGED}\" --daemon\n")),
        "{unit}"
    );
    assert!(!unit.contains(".AppImage"), "{unit}");
    let lines = service_lines(&unit);
    assert!(lines.contains(&"KillMode=process"), "{unit}");
    // The daemon owns its cgroup subtree, so a resource drop-in cannot make the vault-off pane
    // cgroups impossible (review round 4, M2).
    assert!(lines.contains(&"Delegate=yes"), "{unit}");
    assert!(lines.contains(&"Restart=on-failure"), "{unit}");
    assert!(lines.contains(&"WantedBy=default.target"), "{unit}");
    assert_eq!(unit_exec_start(&unit), Some(PathBuf::from(STAGED)));
    assert_eq!(
        secret_env_path(Some(OsStr::new("/run/user/1000")), &name),
        Some(PathBuf::from(
            "/run/user/1000/ferryx/ferryx-daemon-2026.1013.2-0a1b2c3d.env"
        )),
        "each generation unit keeps its own secret env file"
    );
}

#[test]
fn running_generation_gets_zero_systemctl_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let name = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    let path = dir.path().join(format!("{name}.service"));
    for state in [
        "active",
        "activating",
        "reloading",
        "deactivating",
        "refreshing",
    ] {
        let systemctl = FakeSystemctl::with_states(&[(&name, state)]);
        assert_eq!(
            ensure_generation_with(&systemctl, &name, &path, &render(STAGED)),
            Ok(false),
            "{state}"
        );
        assert_eq!(systemctl.mutations(), Vec::<Vec<String>>::new(), "{state}");
        assert!(
            !path.exists(),
            "a busy unit's file must not be rewritten ({state})"
        );
    }
}

#[test]
fn unqueryable_generation_is_an_error_without_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let name = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    let path = dir.path().join(format!("{name}.service"));
    let systemctl = FakeSystemctl::with_states(&[]);
    assert!(ensure_generation_with(&systemctl, &name, &path, &render(STAGED)).is_err());
    assert_eq!(systemctl.mutations(), Vec::<Vec<String>>::new());
    assert!(!path.exists());
}

#[test]
fn idle_generation_is_written_reloaded_and_started_without_enable_now() {
    let dir = tempfile::tempdir().unwrap();
    let name = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    let path = dir.path().join(format!("{name}.service"));
    let content = render(STAGED);
    for state in ["inactive", "failed"] {
        let _ = fs::remove_file(&path);
        let systemctl = FakeSystemctl::with_states(&[(&name, state)]);
        assert_eq!(
            ensure_generation_with(&systemctl, &name, &path, &content),
            Ok(true)
        );
        assert_eq!(
            systemctl.mutations(),
            [
                call(&["daemon-reload"]),
                call(&["reset-failed", &format!("{name}.service")]),
                call(&["start", "--no-block", &format!("{name}.service")]),
            ],
            "{state}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }
    // An unchanged unit file needs no daemon-reload.
    let systemctl = FakeSystemctl::with_states(&[(&name, "inactive")]);
    assert_eq!(
        ensure_generation_with(&systemctl, &name, &path, &content),
        Ok(true)
    );
    assert_eq!(
        systemctl.mutations(),
        [
            call(&["reset-failed", &format!("{name}.service")]),
            call(&["start", "--no-block", &format!("{name}.service")]),
        ]
    );
    for call in systemctl.calls() {
        for forbidden in ["--now", "restart", "stop", "enable", "disable", "kill"] {
            assert!(!call.iter().any(|arg| arg == forbidden), "{call:?}");
        }
    }
}

#[test]
fn older_generation_gets_disable_without_now() {
    let dir = tempfile::tempdir().unwrap();
    let newest = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    let older = generation_unit_name(DEFAULT_UNIT_NAME, OLDER_KEY).unwrap();
    let older_path = dir.path().join(format!("{older}.service"));
    let older_unit =
        render("/home/u/.local/share/ferryx/daemon-runtime/2026.1012.1-ffee0011/ferryx");
    fs::write(&older_path, &older_unit).unwrap();
    // Neither the legacy single unit nor a QA unit sharing the prefix is a generation.
    fs::write(
        dir.path().join("ferryx-daemon.service"),
        render("/opt/ferryx/ferryx"),
    )
    .unwrap();
    fs::write(
        dir.path().join("ferryx-daemon-qa-1.service"),
        render("/opt/qa/ferryx"),
    )
    .unwrap();

    let systemctl = FakeSystemctl::with_states(&[(&older, "active")]);
    let path = dir.path().join(format!("{newest}.service"));
    assert_eq!(
        register_generation_with(
            &systemctl,
            DEFAULT_UNIT_NAME,
            &newest,
            &path,
            &render(STAGED)
        ),
        Ok(true)
    );
    assert_eq!(
        systemctl.calls(),
        [
            call(&["daemon-reload"]),
            call(&["enable", &format!("{newest}.service")]),
            call(&["disable", &format!("{older}.service")]),
        ],
        "registration only enables the newest and disables older generations"
    );
    assert_eq!(
        fs::read_to_string(&older_path).unwrap(),
        older_unit,
        "the older generation's unit file stays, so its running daemon keeps its definition"
    );
}

#[test]
fn retire_older_generations_removes_idle_units_and_keeps_active_and_unverifiable() {
    let dir = tempfile::tempdir().unwrap();
    let newest = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    let idle_old = generation_unit_name(DEFAULT_UNIT_NAME, "2026.1010.1-11111111").unwrap();
    let failed_old = generation_unit_name(DEFAULT_UNIT_NAME, "2026.1011.1-22222222").unwrap();
    let active_old = generation_unit_name(DEFAULT_UNIT_NAME, OLDER_KEY).unwrap();
    let unknown_old = generation_unit_name(DEFAULT_UNIT_NAME, "2026.1013.1-33333333").unwrap();

    let newest_exe = "/home/u/.local/share/ferryx/daemon-runtime/2026.1013.1-a1b2c3d4/ferryx";
    let idle_exe = "/home/u/.local/share/ferryx/daemon-runtime/2026.1010.1-11111111/ferryx";
    let failed_exe = "/home/u/.local/share/ferryx/daemon-runtime/2026.1011.1-22222222/ferryx";
    let active_exe = "/home/u/.local/share/ferryx/daemon-runtime/2026.1012.1-ffee0011/ferryx";
    let unknown_exe = "/home/u/.local/share/ferryx/daemon-runtime/2026.1013.1-33333333/ferryx";

    for (name, exe) in [
        (&newest, newest_exe),
        (&idle_old, idle_exe),
        (&failed_old, failed_exe),
        (&active_old, active_exe),
        (&unknown_old, unknown_exe),
    ] {
        fs::write(dir.path().join(format!("{name}.service")), render(exe)).unwrap();
    }

    // ActiveState for unknown_old is not seeded -> FakeSystemctl returns Err (unverifiable).
    let systemctl = FakeSystemctl::with_states(&[
        (&idle_old, "inactive"),
        (&failed_old, "failed"),
        (&active_old, "active"),
    ]);
    let mut removed =
        retire_older_generations_with(&systemctl, dir.path(), DEFAULT_UNIT_NAME, &newest);
    removed.sort();
    let mut expected = vec![idle_old.clone(), failed_old.clone()];
    expected.sort();
    assert_eq!(removed, expected);

    assert!(dir.path().join(format!("{newest}.service")).exists());
    assert!(!dir.path().join(format!("{idle_old}.service")).exists());
    assert!(!dir.path().join(format!("{failed_old}.service")).exists());
    assert!(dir.path().join(format!("{active_old}.service")).exists());
    assert!(dir.path().join(format!("{unknown_old}.service")).exists());

    let calls = systemctl.calls();
    assert!(
        calls.contains(&call(&["reset-failed", &format!("{failed_old}.service")])),
        "failed retired units must be reset-failed so systemd drops them from memory: {calls:?}"
    );
    assert!(
        !calls.contains(&call(&["reset-failed", &format!("{idle_old}.service")])),
        "inactive units need no reset-failed: {calls:?}"
    );
    assert!(
        calls.contains(&call(&["daemon-reload"])),
        "systemd must be reloaded after removing retired unit files: {calls:?}"
    );
    for c in &calls {
        for forbidden in ["stop", "restart", "kill", "--now", "disable"] {
            assert!(!c.iter().any(|arg| arg == forbidden), "{c:?}");
        }
    }

    let registered = registered_job_executables(dir.path());
    assert!(!registered.contains(&PathBuf::from(idle_exe)));
    assert!(!registered.contains(&PathBuf::from(failed_exe)));
    assert!(registered.contains(&PathBuf::from(newest_exe)));
    assert!(registered.contains(&PathBuf::from(active_exe)));
    assert!(registered.contains(&PathBuf::from(unknown_exe)));
}

/// Opt-out disables every generation and the legacy unit, never with `--now` and never with
/// `stop`/`restart`/`kill`, and leaves every unit file in place (a running daemon keeps its
/// definition). A unit with no file (no legacy unit) is not touched.
#[test]
fn opt_out_disables_every_generation_and_the_legacy_unit_without_now() {
    let dir = tempfile::tempdir().unwrap();
    let newest = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    let older = generation_unit_name(DEFAULT_UNIT_NAME, OLDER_KEY).unwrap();
    let newest_unit = render(STAGED);
    let older_unit =
        render("/home/u/.local/share/ferryx/daemon-runtime/2026.1012.1-ffee0011/ferryx");
    let legacy_unit = render("/opt/ferryx/ferryx");
    fs::write(dir.path().join(format!("{newest}.service")), &newest_unit).unwrap();
    fs::write(dir.path().join(format!("{older}.service")), &older_unit).unwrap();
    fs::write(dir.path().join("ferryx-daemon.service"), &legacy_unit).unwrap();
    // Another base's unit sharing the prefix is not ours.
    fs::write(
        dir.path().join("ferryx-daemon-qa-1.service"),
        render("/opt/qa/ferryx"),
    )
    .unwrap();

    let systemctl = FakeSystemctl::with_states(&[(&newest, "active"), (&older, "active")]);
    assert_eq!(
        remove_login_autostart_with(&systemctl, dir.path(), DEFAULT_UNIT_NAME),
        Ok(())
    );
    let mut calls = systemctl.calls();
    calls.sort();
    let mut expected = vec![
        call(&["disable", &format!("{newest}.service")]),
        call(&["disable", &format!("{older}.service")]),
        call(&["disable", "ferryx-daemon.service"]),
    ];
    expected.sort();
    assert_eq!(calls, expected);
    for call in systemctl.calls() {
        for forbidden in ["--now", "stop", "restart", "kill", "daemon-reload", "start"] {
            assert!(!call.iter().any(|arg| arg == forbidden), "{call:?}");
        }
    }
    assert_eq!(
        fs::read_to_string(dir.path().join(format!("{newest}.service"))).unwrap(),
        newest_unit
    );
    assert_eq!(
        fs::read_to_string(dir.path().join(format!("{older}.service"))).unwrap(),
        older_unit
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("ferryx-daemon.service")).unwrap(),
        legacy_unit
    );

    // Without a legacy unit file, only the generations are disabled.
    fs::remove_file(dir.path().join("ferryx-daemon.service")).unwrap();
    let systemctl = FakeSystemctl::with_states(&[]);
    remove_login_autostart_with(&systemctl, dir.path(), DEFAULT_UNIT_NAME).unwrap();
    assert_eq!(systemctl.calls().len(), 2, "{:?}", systemctl.calls());
}

/// After opt-out the GUI still starts an idle newest generation with `start` through the user
/// manager, never `enable`, so the opt-out survives the start.
#[test]
fn opted_out_launch_starts_the_idle_newest_unit_without_enabling_it() {
    let dir = tempfile::tempdir().unwrap();
    let name = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    let path = dir.path().join(format!("{name}.service"));
    let systemctl = FakeSystemctl::with_states(&[(&name, "inactive")]);
    remove_login_autostart_with(&systemctl, dir.path(), DEFAULT_UNIT_NAME).unwrap();
    assert_eq!(
        ensure_generation_with(&systemctl, &name, &path, &render(STAGED)),
        Ok(true)
    );
    assert_eq!(
        systemctl.mutations(),
        [
            call(&["daemon-reload"]),
            call(&["reset-failed", &format!("{name}.service")]),
            call(&["start", "--no-block", &format!("{name}.service")]),
        ]
    );
    // Opt-out after the start disables it again without stopping it.
    let systemctl = FakeSystemctl::with_states(&[(&name, "active")]);
    remove_login_autostart_with(&systemctl, dir.path(), DEFAULT_UNIT_NAME).unwrap();
    assert_eq!(
        systemctl.calls(),
        [call(&["disable", &format!("{name}.service")])]
    );
}

#[test]
fn opt_out_tries_every_unit_and_reports_each_failure() {
    struct Failing(std::cell::RefCell<Vec<Vec<String>>>);
    impl Systemctl for Failing {
        fn run(&self, args: &[&str]) -> Result<String, String> {
            self.0.borrow_mut().push(call(args));
            Err(format!("refused {}", args[1]))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let newest = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    let older = generation_unit_name(DEFAULT_UNIT_NAME, OLDER_KEY).unwrap();
    fs::write(dir.path().join(format!("{newest}.service")), render(STAGED)).unwrap();
    fs::write(dir.path().join(format!("{older}.service")), render(STAGED)).unwrap();
    let systemctl = Failing(Default::default());
    let error = remove_login_autostart_with(&systemctl, dir.path(), DEFAULT_UNIT_NAME).unwrap_err();
    assert_eq!(
        systemctl.0.borrow().len(),
        2,
        "a failure must not skip the remaining units"
    );
    assert!(error.contains(&newest) && error.contains(&older), "{error}");
}

#[test]
fn generation_units_and_registered_executables_are_discovered() {
    assert!(is_generation_key(KEY));
    assert!(is_generation_key("2026.1013.2-00000000"));
    assert!(
        !is_generation_key("qa-1"),
        "a QA suffix is not a generation key"
    );
    assert!(
        !is_generation_key("2026.1013.2-0A1B2C3D"),
        "the hash is lowercase hex"
    );
    assert!(!is_generation_key("2026.1013.2-0a1b2c3"));
    assert!(!is_generation_key("v2026-0a1b2c3d"));

    let dir = tempfile::tempdir().unwrap();
    let newest = generation_unit_name(DEFAULT_UNIT_NAME, KEY).unwrap();
    let older = generation_unit_name(DEFAULT_UNIT_NAME, OLDER_KEY).unwrap();
    fs::write(dir.path().join(format!("{newest}.service")), render(STAGED)).unwrap();
    fs::write(
        dir.path().join(format!("{older}.service")),
        render("/data/100%/$x/fe\"r"),
    )
    .unwrap();
    fs::write(
        dir.path().join("ferryx-daemon.service"),
        render("/opt/ferryx/ferryx"),
    )
    .unwrap();
    fs::write(dir.path().join("notes.txt"), "ExecStart=/not/a/unit").unwrap();

    let names: Vec<String> = generation_units_in(dir.path(), DEFAULT_UNIT_NAME)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let mut expected = vec![newest.clone(), older.clone()];
    expected.sort();
    assert_eq!(names, expected);

    let mut executables = registered_job_executables(dir.path());
    executables.sort();
    let mut expected = vec![
        PathBuf::from("/data/100%/$x/fe\"r"),
        PathBuf::from(STAGED),
        PathBuf::from("/opt/ferryx/ferryx"),
    ];
    expected.sort();
    assert_eq!(
        executables, expected,
        "every unit's ExecStart (generation, legacy) protects its runtime from garbage collection"
    );
    assert!(registered_job_executables(&dir.path().join("missing")).is_empty());
}

/// The legacy single unit as installed before per-generation units: `ferryx-daemon.service`,
/// enabled through its `default.target.wants` link.
fn install_legacy_unit(unit_dir: &Path) -> (PathBuf, PathBuf) {
    let path = unit_dir.join(format!("{DEFAULT_UNIT_NAME}.service"));
    fs::write(&path, render("/opt/ferryx/ferryx")).unwrap();
    let wants_dir = unit_dir.join("default.target.wants");
    fs::create_dir_all(&wants_dir).unwrap();
    let wants = wants_dir.join(format!("{DEFAULT_UNIT_NAME}.service"));
    std::os::unix::fs::symlink(&path, &wants).unwrap();
    (path, wants)
}

/// Commands that could end a running legacy daemon.
fn assert_never_stops(calls: &[Vec<String>]) {
    for call in calls {
        for forbidden in [
            "--now",
            "stop",
            "restart",
            "kill",
            "try-restart",
            "reload-or-restart",
        ] {
            assert!(
                !call.iter().any(|arg| arg == forbidden),
                "forbidden systemctl call {call:?}"
            );
        }
    }
}

/// Todo 14: an Alive or Unknown legacy owner keeps its running unit and unit file; the unit only
/// loses login autostart (`disable` without `--now`), and a second run issues no call.
#[test]
fn legacy_unit_with_alive_or_unknown_owner_is_only_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let (path, wants) = install_legacy_unit(dir.path());
    let unit = format!("{DEFAULT_UNIT_NAME}.service");
    let systemctl = FakeSystemctl::with_states(&[(DEFAULT_UNIT_NAME, "active")]);
    assert_eq!(
        migrate_legacy_unit_with(&systemctl, DEFAULT_UNIT_NAME, &path, false),
        Ok(true)
    );
    assert_eq!(systemctl.calls(), [call(&["disable", &unit])]);
    assert_never_stops(&systemctl.calls());
    assert!(path.exists(), "the running legacy unit keeps its file");

    // The real `disable` drops the wants link; the next run sees a disabled unit.
    fs::remove_file(&wants).unwrap();
    let again = FakeSystemctl::with_states(&[(DEFAULT_UNIT_NAME, "active")]);
    assert_eq!(
        migrate_legacy_unit_with(&again, DEFAULT_UNIT_NAME, &path, false),
        Ok(false)
    );
    assert!(
        again.calls().is_empty(),
        "the second run issues nothing: {:?}",
        again.calls()
    );
}

/// Todo 14: an Absent legacy owner's idle unit is disabled and removed once (no stop), and the
/// second run issues no call.
#[test]
fn legacy_unit_with_absent_owner_is_removed_once() {
    for state in ["inactive", "failed"] {
        let dir = tempfile::tempdir().unwrap();
        let (path, wants) = install_legacy_unit(dir.path());
        let unit = format!("{DEFAULT_UNIT_NAME}.service");
        let systemctl = FakeSystemctl::with_states(&[(DEFAULT_UNIT_NAME, state)]);
        assert_eq!(
            migrate_legacy_unit_with(&systemctl, DEFAULT_UNIT_NAME, &path, true),
            Ok(true)
        );
        assert_eq!(
            systemctl.mutations(),
            [call(&["disable", &unit]), call(&["daemon-reload"])],
            "{state}"
        );
        assert_never_stops(&systemctl.calls());
        assert!(!path.exists(), "{state}: the idle legacy unit is removed");

        fs::remove_file(&wants).unwrap();
        let again = FakeSystemctl::with_states(&[]);
        assert_eq!(
            migrate_legacy_unit_with(&again, DEFAULT_UNIT_NAME, &path, true),
            Ok(false)
        );
        assert!(
            again.calls().is_empty(),
            "the second run issues nothing: {:?}",
            again.calls()
        );
    }
}

/// A legacy unit that is still busy, or whose state cannot be read, is never removed or stopped
/// even when admission saw no owner; it only loses login autostart.
#[test]
fn busy_or_unreadable_legacy_unit_is_kept_for_an_absent_owner() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = install_legacy_unit(dir.path());
    let systemctl = FakeSystemctl::with_states(&[(DEFAULT_UNIT_NAME, "activating")]);
    assert_eq!(
        migrate_legacy_unit_with(&systemctl, DEFAULT_UNIT_NAME, &path, true),
        Ok(true)
    );
    assert_eq!(
        systemctl.mutations(),
        [call(&["disable", &format!("{DEFAULT_UNIT_NAME}.service")])]
    );
    assert!(path.exists());

    let unreadable = FakeSystemctl::with_states(&[]);
    assert!(migrate_legacy_unit_with(&unreadable, DEFAULT_UNIT_NAME, &path, true).is_err());
    assert_never_stops(&unreadable.calls());
    assert!(
        path.exists(),
        "an unreadable unit state is never treated as idle"
    );
}

/// Answers `show-user` with `linger` and `enable-linger` with `enable`, recording every call. A
/// successful enable turns later `show-user` answers to `yes`.
struct FakeLoginctl {
    linger: Result<&'static str, &'static str>,
    enable: Result<(), &'static str>,
    calls: std::cell::RefCell<Vec<Vec<String>>>,
}

impl FakeLoginctl {
    fn new(linger: Result<&'static str, &'static str>, enable: Result<(), &'static str>) -> Self {
        Self {
            linger,
            enable,
            calls: Default::default(),
        }
    }

    fn enables(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|call| call.iter().any(|arg| arg == "enable-linger"))
            .count()
    }
}

impl Loginctl for FakeLoginctl {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        self.calls.borrow_mut().push(call(args));
        if args.contains(&"enable-linger") {
            return self.enable.map(|()| String::new()).map_err(str::to_string);
        }
        if self.enable.is_ok() && self.enables() > 0 {
            return Ok("yes".to_string());
        }
        self.linger.map(str::to_string).map_err(str::to_string)
    }
}

/// `is-enabled` for exactly the listed units; every other unit answers like a disabled one.
struct EnabledUnits(&'static [&'static str]);

impl Systemctl for EnabledUnits {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        match args {
            ["is-enabled", unit] if self.0.contains(unit) => Ok("enabled".to_string()),
            _ => Err("disabled".to_string()),
        }
    }
}

const MISSING: &str = "loginctl: No such file or directory (os error 2)";
const DENIED: &str = "Could not enable linger: Interactive authentication required.";

fn boot(loginctl: &FakeLoginctl, enabled: &'static [&'static str]) -> BootStart {
    let dir = tempfile::tempdir().unwrap();
    install_legacy_unit(dir.path());
    boot_start_with(
        &EnabledUnits(enabled),
        loginctl,
        dir.path(),
        DEFAULT_UNIT_NAME,
        Some("dev"),
    )
}

#[test]
fn linger_already_on_is_left_alone() {
    let loginctl = FakeLoginctl::new(Ok("yes"), Ok(()));
    assert_eq!(enable_linger_with(&loginctl, "dev"), Ok(()));
    assert_eq!(loginctl.enables(), 0);
    let report = boot(&loginctl, &["ferryx-daemon.service"]);
    assert_eq!(report.state, BootStartState::AfterReboot);
    assert_eq!(report.fix, None);
}

#[test]
fn linger_off_is_enabled_without_a_prompt_or_sudo() {
    let loginctl = FakeLoginctl::new(Ok("no"), Ok(()));
    assert_eq!(enable_linger_with(&loginctl, "dev"), Ok(()));
    assert_eq!(
        loginctl.calls.borrow().last(),
        Some(&call(&["--no-ask-password", "enable-linger", "dev"]))
    );
    let report = boot(&loginctl, &["ferryx-daemon.service"]);
    assert_eq!(report.state, BootStartState::AfterReboot);
}

#[test]
fn denied_linger_reports_the_command() {
    let loginctl = FakeLoginctl::new(Ok("no"), Err(DENIED));
    assert_eq!(
        enable_linger_with(&loginctl, "dev"),
        Err(DENIED.to_string())
    );
    let report = boot(&loginctl, &["ferryx-daemon.service"]);
    assert_eq!(report.state, BootStartState::Never);
    assert_eq!(report.fix, Some(linger_command("dev")));
}

#[test]
fn missing_loginctl_reports_the_command() {
    let loginctl = FakeLoginctl::new(Err(MISSING), Err(MISSING));
    assert_eq!(
        enable_linger_with(&loginctl, "dev"),
        Err(MISSING.to_string())
    );
    let report = boot(&loginctl, &["ferryx-daemon.service"]);
    assert_eq!(report.state, BootStartState::Never);
    assert_eq!(report.fix, Some(linger_command("dev")));
}

#[test]
fn a_unit_that_is_not_enabled_will_not_start() {
    let loginctl = FakeLoginctl::new(Ok("yes"), Ok(()));
    let report = boot(&loginctl, &[]);
    assert_eq!(report.state, BootStartState::Never);
    assert_eq!(report.fix.as_deref(), Some("ferryx-cli service install"));
}
