//! Shared test harness for `ferryx-daemon` integration test targets.

pub mod hermetic_home;

#[cfg(unix)]
use std::path::Path;

/// Leaves a socket node at `path` that nobody listens on, as an exited daemon leaves behind.
#[cfg(unix)]
pub fn stale_unix_socket(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: `sockaddr_un` is plain old data; all-zero bytes are a valid (empty) address.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    assert!(
        bytes.len() < address.sun_path.len(),
        "socket path too long: {}",
        path.display()
    );
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: a plain syscall with constant arguments; the result is checked before use.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
    // SAFETY: `address` is a valid, NUL-terminated `sockaddr_un` that outlives the call, and the
    // length passed is its size.
    let bound = unsafe {
        libc::bind(
            fd,
            std::ptr::addr_of!(address).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    let error = std::io::Error::last_os_error();
    // SAFETY: `fd` is the descriptor `socket` returned above and nothing else owns it.
    unsafe { libc::close(fd) };
    assert_eq!(bound, 0, "bind {}: {error}", path.display());
}

/// Removes a fixture root, retrying `DirectoryNotEmpty` while background writers settle.
pub fn remove_root(root: tempfile::TempDir) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match std::fs::remove_dir_all(root.path()) {
            Err(error)
                if error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::yield_now();
            }
            result => return result,
        }
    }
}

/// A pane program that runs as `mhc`: `cat` under that name prints a marker, then idles on the PTY.
#[cfg(unix)]
pub fn mhc_command(bin: &Path) -> portable_pty::CommandBuilder {
    let marker = bin.join("running");
    std::fs::write(&marker, MHC_RUNNING).unwrap();
    let mhc = bin.join("mhc");
    std::os::unix::fs::symlink("/bin/cat", &mhc).unwrap();
    let mut command = portable_pty::CommandBuilder::new(&mhc);
    command.arg(&marker);
    command.arg("-");
    command
}

#[cfg(unix)]
const MHC_RUNNING: &str = "mhc-pane-running";

#[cfg(unix)]
pub async fn await_mhc_running(server: &ferryx_daemon::daemon::DaemonServer, session_id: &str) {
    let (mut output, mut live) = server
        .terminal_service()
        .output_hub()
        .observe_for_test(session_id)
        .expect("the pane publishes output");
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !output
            .windows(MHC_RUNNING.len())
            .any(|window| window == MHC_RUNNING.as_bytes())
        {
            let chunk = live.recv().await.expect("the pane stays open");
            output.extend_from_slice(&chunk.bytes);
        }
    })
    .await
    .expect("the pane runs mhc");
}

pub fn init_test_git_repo(dir: &std::path::Path) {
    for args in [
        ["init", "."].as_slice(),
        ["config", "user.email", "test@example.com"].as_slice(),
        ["config", "user.name", "Test User"].as_slice(),
    ] {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    std::fs::write(dir.join("README.md"), "seed\n").expect("write README");
    for args in [
        ["add", "README.md"].as_slice(),
        ["commit", "-m", "init"].as_slice(),
    ] {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Re-exports `ferryx_paired_host_runtime::test_e2e_relay` plus helpers that pair against a live
/// `RelayClient` and `RemoteGatewayState` for daemon paired-host test suites.
pub mod test_e2e_relay {
    use std::time::Duration;

    use ferryx_daemon::paired_host::{
        inventory::{GrantScope, HostAttach, HostView, Pairing},
        secure_http,
        service::PairedHostService,
    };
    use ferryx_daemon::remote::{
        attach_identity::load_or_generate_canonical_attach_identity,
        auth::{AuthManager, DeviceAccessScope, DevicePermission},
        relay_client::RelayClient,
        state::RemoteGatewayState,
    };
    #[allow(unused_imports)]
    pub use ferryx_paired_host_runtime::test_e2e_relay::{
        AllocationHook, MockE2eDirect, MockE2eRelay,
    };

    pub async fn pair_running_host(
        service: &PairedHostService,
        relay: &RelayClient,
        auth: &AuthManager,
        relay_origin: &str,
        scope: DeviceAccessScope,
    ) -> anyhow::Result<HostView> {
        relay_ready(relay).await?;
        let grant = auth
            .issue_test_grant(DevicePermission::Control, scope)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let (client_key, machine_key) = ferryx_foundation::blocking::run_blocking(|| {
            let client = secure_http::client_attach_public_key()
                .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.code))?;
            let machine = load_or_generate_canonical_attach_identity().map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
            })?;
            Ok((client, machine.public_key))
        })
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let (token, device) = auth
            .exchange_pairing_code_from(&grant, "Ferryx Desktop", None, Some(&client_key), None)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        service
            .test_pair_announced(
                Pairing {
                    relay_origin: relay_origin.to_owned(),
                    machine_id: relay.machine_id().to_owned(),
                    display_label: "Fixture host".into(),
                    grant_scope: match scope {
                        DeviceAccessScope::Machine => GrantScope::Machine,
                        DeviceAccessScope::Mirror => GrantScope::Mirror,
                    },
                    device_token: token,
                },
                &device.id,
                HostAttach {
                    machine_attach_public_key: machine_key,
                    enrollment_epoch: String::new(),
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!(error.code))
    }

    pub async fn pair_gateway(
        service: &PairedHostService,
        gateway: &RemoteGatewayState,
        relay_origin: &str,
    ) -> anyhow::Result<HostView> {
        pair_gateway_at(service, gateway, relay_origin, DeviceAccessScope::Machine).await
    }

    pub async fn pair_gateway_at(
        service: &PairedHostService,
        gateway: &RemoteGatewayState,
        relay_origin: &str,
        scope: DeviceAccessScope,
    ) -> anyhow::Result<HostView> {
        let relay = gateway
            .relay_client
            .read()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("relay client not published"))?;
        pair_running_host(service, &relay, &gateway.auth_manager, relay_origin, scope).await
    }

    pub async fn relay_ready(relay: &RelayClient) -> anyhow::Result<()> {
        tokio::time::timeout(
            Duration::from_secs(30),
            relay.subscribe_lease_capability().wait_for(Option::is_some),
        )
        .await??;
        relay.allocate_opaque_session().await?;
        Ok(())
    }
}
