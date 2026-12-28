//! Live SSH QA integration tests for `ssh::daemon_route` that open a `terminal::paired_daemon::Proxy`.
//! Pure unit tests live in `ferryx-paired-host-runtime`.

use super::daemon_route::*;
use crate::paired_host::inventory::HostView;
use crate::paired_host::service::PairedHostService;
use crate::ssh::daemon_probe::DaemonProbe;
use crate::ssh::SshHost;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use std::sync::Arc;
use std::time::Duration;

fn custom_code(error: &IpcError) -> Option<&str> {
    match &error.code {
        IpcErrorCode::Custom(code) => Some(code.as_str()),
        _ => None,
    }
}

fn live_host(alias_var: &str) -> SshHost {
    SshHost {
        os: None,
        id: format!("install-live-{alias_var}"),
        label: "SSH install live QA".into(),
        hostname: std::env::var(alias_var).expect("explicit SSH QA host alias"),
        username: None,
        port: None,
        identity_file: None,
        jump_host: None,
        source: crate::ssh::SshHostSource::Manual,
        auth_method: crate::ssh::SshAuthMethod::Agent,
        disabled: None,
        shell: None,
    }
}

/// QA for todo 5 on a disposable POSIX target with no Ferryx: the first route installs the
/// pinned `ferryx-cli` from `FERRYX_ORIGIN`, starts its service, links, and opens a session.
#[tokio::test]
#[ignore = "requires FERRYX_SSH_INSTALL_QA_HOST (a disposable target without Ferryx), FERRYX_SSH_INSTALL_QA_REPO and FERRYX_ORIGIN"]
async fn live_route_installs_ferryx_and_opens_a_session() {
    let host = live_host("FERRYX_SSH_INSTALL_QA_HOST");
    // A pane's SSH host is a saved host: paired operations find their SSH forward through the
    // daemon's host store. Only an isolated data dir is written.
    assert!(
        std::env::var_os("FERRYX_DATA_DIR").is_some(),
        "set FERRYX_DATA_DIR to a scratch dir: this test writes its SSH host store"
    );
    let store = crate::daemon::server::daemon_ssh_store_path();
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    std::fs::write(
        &store,
        serde_json::to_vec(&crate::ipc::ssh::SshHostStore {
            hosts: vec![host.clone()],
            tombstones: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();
    let before = crate::ssh::daemon_probe::probe(&host).await.expect("probe");
    assert!(matches!(before, DaemonProbe::NotInstalled), "{before:?}");
    println!("QA_PROBE_BEFORE={before:?}");
    let dir = tempfile::tempdir().unwrap();
    let service = PairedHostService::open(dir.path().to_path_buf());
    let view = route(&service, &host)
        .await
        .expect("route installs and links");
    println!(
        "QA_ROUTE_OK host_id={} generation={}",
        view.host_id, view.generation.0
    );
    let after = crate::ssh::daemon_probe::probe(&host).await.expect("probe");
    println!("QA_PROBE_AFTER={after:?}");
    assert!(
        matches!(after, DaemonProbe::Daemon { ref version, .. } if version.contains(crate::ipc::ssh::node_install_version()))
    );
    let session = create_session(
        &service,
        &view,
        DaemonSessionRequest {
            client_request_id: uuid::Uuid::new_v4().to_string(),
            repo_path: std::env::var("FERRYX_SSH_INSTALL_QA_REPO").expect("target repo path"),
            cwd_relative: None,
            cols: 120,
            rows: 30,
            startup: crate::ipc::terminal::paired_resume_startup(None),
            shell: None,
        },
    )
    .await
    .expect("session opens on the installed daemon");
    println!("QA_SESSION_OK session_id={}", session.target.session_id);
    let output = live_shell_round_trip(&service, &view, &session.target).await;
    println!("QA_SHELL_OUTPUT_OK bytes={}", output.len());

    // Restart the target daemon (a cold restart: kill it, start the service again). Its
    // saved mode stays Off; the SSH-linked device must bring the loopback gateway back so this
    // link's stored lease works again without a new grant (route/link is not called again).
    let restart = tokio::process::Command::new("ssh")
        .arg(&host.hostname)
        // `[f]` keeps pkill/pgrep from matching this very shell's command line.
        .arg("old=$(pgrep -f '[f]erryx-cli --daemon' | tr '\\n' ' '); pkill -f '[f]erryx-cli --daemon'; for i in $(seq 50); do pgrep -f '[f]erryx-cli --daemon' >/dev/null || break; sleep 0.1; done; ~/.ferryx/bin/ferryx-cli service install >/dev/null 2>&1; rc=$?; for i in $(seq 100); do ss -ltn | grep -q '127.0.0.1:43821 ' && break; sleep 0.1; done; echo \"rc=$rc loopback_listen=$(ss -ltn | grep -c '127.0.0.1:43821 ') any_listen=$(ss -ltn | grep -c ':43821 ') old_pid=$old new_pid=$(pgrep -f '[f]erryx-cli --daemon' | tr '\\n' ' ')\"")
        .output()
        .await
        .expect("ssh restart");
    println!(
        "QA_TARGET_RESTART {}",
        String::from_utf8_lossy(&restart.stdout).trim()
    );
    let old = live_shell_attach_error(&service, &view, &session.target).await;
    println!("QA_OLD_SESSION_AFTER_COLD_RESTART={old}");
    let reopened = create_session(
        &service,
        &view,
        DaemonSessionRequest {
            client_request_id: uuid::Uuid::new_v4().to_string(),
            repo_path: std::env::var("FERRYX_SSH_INSTALL_QA_REPO").expect("target repo path"),
            cwd_relative: None,
            cols: 120,
            rows: 30,
            startup: crate::ipc::terminal::paired_resume_startup(None),
            shell: None,
        },
    )
    .await
    .expect("the stored lease reaches the restored loopback gateway without a new grant");
    let output = live_shell_round_trip(&service, &view, &reopened.target).await;
    println!(
        "QA_AFTER_RESTART_SHELL_OUTPUT_OK session_id={} bytes={}",
        reopened.target.session_id,
        output.len()
    );
    close_session(
        &service,
        &view.host_id,
        view.generation,
        &reopened.target,
        false,
    )
        .await
        .expect("the reopened session closes on the target");
    assert_eq!(install_progress(&host.id), None);
}

/// Attaches to the target session the way a pane does, types a command and returns the output
/// once the command's computed result appears (the typed text alone does not contain it).
async fn live_shell_round_trip(
    service: &PairedHostService,
    view: &HostView,
    target: &crate::remote::machine_protocol::RemoteTerminalTarget,
) -> String {
    use crate::terminal::paired_daemon::{Descriptor, Proxy};
    let hub = Arc::new(crate::terminal::output_hub::TerminalOutputHub::default());
    let id = crate::remote::machine_protocol::proxy_backend_id(&view.host_id, target).unwrap();
    let mut output = hub.register_session(&id);
    let mut proxy = Proxy::new(
        Descriptor {
            host_id: view.host_id.clone(),
            generation: view.generation,
            target: target.clone(),
            after_sequence: None,
        },
        Arc::clone(&hub),
    )
    .expect("proxy");
    proxy
        .reattach(&crate::paired_host::client::MachineClient::new(), service)
        .await
        .expect("the pane attaches through the daemon route");
    let generation = proxy.controller().expect("attached as controller");
    proxy
        .write(generation, b"echo FERRYX_QA_$((6*7))_DONE\n")
        .await
        .expect("input reaches the target shell");
    let mut seen = String::new();
    tokio::time::timeout(Duration::from_secs(60), async {
        while !seen.contains("FERRYX_QA_42_DONE") {
            proxy.receive().await.expect("output stream");
            while let Ok(chunk) = output.try_recv() {
                seen.push_str(&String::from_utf8_lossy(&chunk.bytes));
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("shell output never showed the command's result: {seen:?}"));
    proxy.detach().await.expect("detach");
    seen
}

/// The error code a pane gets reattaching to `target` (a cold restart ended its PTY).
async fn live_shell_attach_error(
    service: &PairedHostService,
    view: &HostView,
    target: &crate::remote::machine_protocol::RemoteTerminalTarget,
) -> String {
    use crate::terminal::paired_daemon::{Descriptor, Proxy};
    let hub = Arc::new(crate::terminal::output_hub::TerminalOutputHub::default());
    let mut proxy = Proxy::new(
        Descriptor {
            host_id: view.host_id.clone(),
            generation: view.generation,
            target: target.clone(),
            after_sequence: None,
        },
        hub,
    )
    .expect("proxy");
    match proxy
        .reattach(&crate::paired_host::client::MachineClient::new(), service)
        .await
    {
        Ok(()) => "attached".into(),
        Err(error) => error.code,
    }
}

/// QA for todo 5: a target with neither curl nor wget on its PATH fails at the download stage.
#[tokio::test]
#[ignore = "requires FERRYX_SSH_NOFETCH_QA_HOST (a target whose PATH has no curl or wget)"]
async fn live_route_without_curl_or_wget_fails_at_download() {
    let host = live_host("FERRYX_SSH_NOFETCH_QA_HOST");
    let dir = tempfile::tempdir().unwrap();
    let service = PairedHostService::open(dir.path().to_path_buf());
    let error = route(&service, &host).await.expect_err("no fetch tool");
    println!(
        "QA_NOFETCH_ERROR={}",
        serde_json::to_string(&error).unwrap()
    );
    assert_eq!(
        custom_code(&error),
        Some(crate::ipc::ssh::SSH_NODE_INSTALL_FAILED)
    );
    assert_eq!(error.details.as_ref().unwrap()["stage"], "download");
}
