use super::*;
use crate::ssh::{SshAuthMethod, SshHostSource};
use std::cell::Cell;

fn host(id: &str, hostname: &str) -> SshHost {
    SshHost {
        os: None,
        id: id.into(),
        label: "Probe".into(),
        hostname: hostname.into(),
        username: None,
        port: None,
        identity_file: None,
        jump_host: None,
        source: SshHostSource::Manual,
        auth_method: SshAuthMethod::Agent,
        disabled: None,
        shell: None,
    }
}

fn attach_key() -> String {
    STANDARD.encode([7u8; 32])
}

fn full_identity() -> String {
    format!(
        "{{\"machineId\":\"machine-b\",\"publicKey\":\"pk\",\"attachPublicKey\":\"{}\",\"gatewayPort\":43821}}",
        attach_key()
    )
}

fn marker_in(command: &str) -> String {
    let tail = command
        .split(MARKER_PREFIX)
        .nth(1)
        .expect("marker in command");
    format!("{MARKER_PREFIX}{}", &tail[..32])
}

fn frame(marker: &str, state: &str, version: &str, identity: &str) -> Vec<u8> {
    format!("{marker}\0{state}\0{version}\0{identity}\0").into_bytes()
}

async fn probe_answering(
    cache: &ProbeCache,
    host: &SshHost,
    state: &str,
    version: &str,
    identity: &str,
) -> Result<DaemonProbe, IpcError> {
    probe_cached_with(
        cache,
        host,
        RemoteExecutor::Sh,
        Instant::now(),
        |command, _| {
            let bytes = frame(&marker_in(&command), state, version, identity);
            std::future::ready(Ok(bytes))
        },
    )
    .await
}

fn expected_daemon() -> DaemonProbe {
    DaemonProbe::Daemon {
        machine_id: "machine-b".into(),
        attach_public_key: attach_key(),
        gateway_port: 43821,
        version: "2026.1216.1".into(),
    }
}

#[tokio::test]
async fn reports_each_outcome() {
    let target = host("h", "b.example");
    let cache = ProbeCache::default();
    assert_eq!(
        probe_answering(
            &cache,
            &target,
            "found",
            "ferryx-cli 2026.1216.1",
            &full_identity()
        )
        .await
        .unwrap(),
        expected_daemon()
    );

    let cache = ProbeCache::default();
    assert_eq!(
        probe_answering(&cache, &target, "none", "", "")
            .await
            .unwrap(),
        DaemonProbe::NotInstalled
    );

    let old_identity = "{\"machineId\":\"machine-b\",\"publicKey\":\"pk\"}";
    assert_eq!(
        probe_answering(
            &cache,
            &target,
            "found",
            "ferryx-cli 2026.1101.1",
            old_identity
        )
        .await
        .unwrap(),
        DaemonProbe::Incompatible {
            version: Some("2026.1101.1".into())
        }
    );
    assert_eq!(
        probe_answering(&cache, &target, "found", "ferryx-cli 2026.0901.1", "")
            .await
            .unwrap(),
        DaemonProbe::Incompatible {
            version: Some("2026.0901.1".into())
        }
    );
    assert_eq!(
        probe_answering(&cache, &target, "found", "", "")
            .await
            .unwrap(),
        DaemonProbe::Incompatible { version: None }
    );
}

#[tokio::test]
async fn malformed_output_is_a_parse_error() {
    let target = host("h", "b.example");
    let cache = ProbeCache::default();
    let bad_key = full_identity().replace(&attach_key(), "c2hvcnQ=");
    let zero_port = full_identity().replace("43821", "0");
    let spaced_id = full_identity().replace("machine-b", "machine b");
    let cases = [
        ("found", "ferryx-cli 1", "not json"),
        ("found", "ferryx-cli 1", bad_key.as_str()),
        ("found", "ferryx-cli 1", zero_port.as_str()),
        ("found", "ferryx-cli 1", spaced_id.as_str()),
        ("found", "", full_identity().as_str()),
        ("maybe", "ferryx-cli 1", ""),
    ]
    .map(|(s, v, i)| (s.to_owned(), v.to_owned(), i.to_owned()));
    for (state, version, identity) in cases {
        let err = match probe_answering(&cache, &target, &state, &version, &identity).await {
            Err(err) => err,
            Ok(probe) => panic!("{state}/{version}/{identity} must be refused, got {probe:?}"),
        };
        assert_eq!(err.code, IpcErrorCode::ParseError);
    }

    for bytes in [
        b"FERRYX_DAEMON_PROBE_V1_ffffffffffffffffffffffffffffffff\0none\0\0\0".to_vec(),
        Vec::new(),
    ] {
        let err = probe_cached_with(
            &cache,
            &target,
            RemoteExecutor::Sh,
            Instant::now(),
            |_, _| std::future::ready(Ok(bytes)),
        )
        .await
        .expect_err("a frame without this run's marker is refused");
        assert_eq!(err.code, IpcErrorCode::ParseError);
    }
    let err = probe_cached_with(
        &cache,
        &target,
        RemoteExecutor::Sh,
        Instant::now(),
        |command, _| {
            let mut bytes = frame(&marker_in(&command), "none", "", "");
            bytes.extend_from_slice(b"extra\0");
            std::future::ready(Ok(bytes))
        },
    )
    .await
    .expect_err("an extra field is refused");
    assert_eq!(err.code, IpcErrorCode::ParseError);
}

#[tokio::test]
async fn caches_only_a_found_daemon_for_the_same_endpoint() {
    let cache = ProbeCache::default();
    let target = host("h", "b.example");
    let runs = Cell::new(0);
    let run_found = |command: String, _: Duration| {
        runs.set(runs.get() + 1);
        std::future::ready(Ok(frame(
            &marker_in(&command),
            "found",
            "ferryx-cli 2026.1216.1",
            &full_identity(),
        )))
    };
    let now = Instant::now();
    probe_cached_with(&cache, &target, RemoteExecutor::Sh, now, run_found)
        .await
        .unwrap();
    let cached = probe_cached_with(&cache, &target, RemoteExecutor::Sh, now, run_found)
        .await
        .unwrap();
    assert_eq!(cached, expected_daemon());
    assert_eq!(runs.get(), 1);

    let moved = host("h", "c.example");
    probe_cached_with(&cache, &moved, RemoteExecutor::Sh, now, run_found)
        .await
        .unwrap();
    assert_eq!(
        runs.get(),
        2,
        "an edited endpoint under the same id re-probes"
    );

    let later = now + DAEMON_CACHE_TTL;
    probe_cached_with(&cache, &moved, RemoteExecutor::Sh, later, run_found)
        .await
        .unwrap();
    assert_eq!(runs.get(), 3, "an expired entry re-probes");

    cache.forget("h");
    let err = probe_cached_with(&cache, &moved, RemoteExecutor::Sh, later, |_, _| {
        runs.set(runs.get() + 1);
        std::future::ready(Err(runtime::error(
            IpcErrorCode::IoError,
            "transport",
            "Connection refused",
        )))
    })
    .await;
    assert!(err.is_err());
    assert!(cache.get(&moved, later).is_none());

    let not_installed = probe_answering(&cache, &moved, "none", "", "")
        .await
        .unwrap();
    assert_eq!(not_installed, DaemonProbe::NotInstalled);
    assert!(
        cache.get(&moved, Instant::now()).is_none(),
        "an install must be seen on the next probe"
    );
}

/// `$HOME/.ferryx/bin` is the first candidate, so a fake install there wins on any test host.
#[cfg(unix)]
#[tokio::test]
async fn posix_script_reads_a_fake_install() {
    use std::os::unix::fs::PermissionsExt;

    async fn run_with_cli(body: &str) -> Result<DaemonProbe, IpcError> {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".ferryx/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cli = bin.join("ferryx-cli");
        std::fs::write(&cli, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home_path = home.path().to_path_buf();
        probe_cached_with(
            &ProbeCache::default(),
            &host("h", "b.example"),
            RemoteExecutor::Sh,
            Instant::now(),
            |command, _| async move {
                let output = tokio::process::Command::new("sh")
                    .arg("-c")
                    .arg(command)
                    .env("HOME", &home_path)
                    .output()
                    .await
                    .unwrap();
                assert!(output.status.success());
                Ok(output.stdout)
            },
        )
        .await
    }

    let found = run_with_cli(&format!(
        "case \"$1\" in --version) echo 'ferryx-cli 2026.1216.1';; \
         direct-trust) echo 'noise'; echo '{}';; esac",
        full_identity()
    ))
    .await
    .unwrap();
    assert_eq!(found, expected_daemon());

    let old = run_with_cli(
        "case \"$1\" in --version) echo 'ferryx-cli 2026.0901.1';; \
         *) echo 'unknown command' >&2; exit 1;; esac",
    )
    .await
    .unwrap();
    assert_eq!(
        old,
        DaemonProbe::Incompatible {
            version: Some("2026.0901.1".into())
        }
    );
}
