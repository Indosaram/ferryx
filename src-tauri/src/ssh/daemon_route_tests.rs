use super::*;
use std::cell::Cell;

fn daemon() -> DaemonProbe {
    DaemonProbe::Daemon {
        machine_id: "machine-b".into(),
        attach_public_key: "pk".into(),
        gateway_port: 43821,
        version: "2026.12.16".into(),
    }
}

fn custom_code(error: &IpcError) -> Option<&str> {
    match &error.code {
        IpcErrorCode::Custom(code) => Some(code.as_str()),
        _ => None,
    }
}

fn absent() -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(crate::paired_host::ssh_forward::SSH_DAEMON_NOT_RUNNING.into()),
        "SSH command failed (exit 3)",
    )
}

struct Calls {
    probe: Cell<u32>,
    install: Cell<u32>,
    link: Cell<u32>,
    start: Cell<u32>,
}

impl Calls {
    fn new() -> Self {
        Self {
            probe: Cell::new(0),
            install: Cell::new(0),
            link: Cell::new(0),
            start: Cell::new(0),
        }
    }

    fn counts(&self) -> (u32, u32, u32, u32) {
        (
            self.probe.get(),
            self.install.get(),
            self.link.get(),
            self.start.get(),
        )
    }
}

/// Routes with scripted answers: one probe result per probe call, then the install result.
async fn route_scripted(
    probes: Vec<DaemonProbe>,
    install_result: Result<(), IpcError>,
    calls: &Calls,
    link_results: Vec<Result<u32, IpcError>>,
    start_result: Result<(), IpcError>,
) -> Result<u32, IpcError> {
    let probes = std::cell::RefCell::new(probes.into_iter());
    let results = std::cell::RefCell::new(link_results.into_iter());
    route_with(
        "host-b",
        || {
            calls.probe.set(calls.probe.get() + 1);
            std::future::ready(Ok(probes.borrow_mut().next().expect("probe result")))
        },
        || {
            calls.install.set(calls.install.get() + 1);
            std::future::ready(install_result)
        },
        |identity| {
            assert_eq!(identity.machine_id, "machine-b");
            assert_eq!(identity.gateway_port, 43821);
            calls.link.set(calls.link.get() + 1);
            std::future::ready(results.borrow_mut().next().expect("link result"))
        },
        || {
            calls.start.set(calls.start.get() + 1);
            std::future::ready(start_result)
        },
    )
    .await
}

async fn route_answering(
    probe: DaemonProbe,
    calls: &Calls,
    link_results: Vec<Result<u32, IpcError>>,
    start_result: Result<(), IpcError>,
) -> Result<u32, IpcError> {
    route_scripted(vec![probe], Ok(()), calls, link_results, start_result).await
}

fn install_failed(stage: &str) -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(crate::ipc::ssh::SSH_NODE_INSTALL_FAILED.into()),
        "install failed",
    )
    .with_details(serde_json::json!({ "stage": stage }))
}

#[tokio::test]
async fn not_installed_is_installed_probed_again_and_linked() {
    let calls = Calls::new();
    let linked = route_scripted(
        vec![DaemonProbe::NotInstalled, daemon()],
        Ok(()),
        &calls,
        vec![Ok(5)],
        Ok(()),
    )
    .await;
    assert_eq!(linked.unwrap(), 5);
    assert_eq!(calls.counts(), (2, 1, 1, 0));
}

#[tokio::test]
async fn incompatible_cli_is_upgraded_probed_again_and_linked() {
    let calls = Calls::new();
    let linked = route_scripted(
        vec![
            DaemonProbe::Incompatible {
                version: Some("2026.11.1".into()),
            },
            daemon(),
        ],
        Ok(()),
        &calls,
        vec![Err(absent()), Ok(6)],
        Ok(()),
    )
    .await;
    assert_eq!(linked.unwrap(), 6);
    assert_eq!(calls.counts(), (2, 1, 2, 1));
}

#[tokio::test]
async fn failed_install_keeps_its_stage_and_never_probes_again_or_links() {
    let calls = Calls::new();
    let error = route_scripted(
        vec![DaemonProbe::NotInstalled],
        Err(install_failed("download")),
        &calls,
        Vec::new(),
        Ok(()),
    )
    .await
    .unwrap_err();
    assert_eq!(
        custom_code(&error),
        Some(crate::ipc::ssh::SSH_NODE_INSTALL_FAILED)
    );
    assert_eq!(error.details.as_ref().unwrap()["stage"], "download");
    assert_eq!(calls.counts(), (1, 1, 0, 0));
}

#[tokio::test]
async fn install_that_leaves_no_usable_cli_fails_at_verify() {
    for second in [
        DaemonProbe::NotInstalled,
        DaemonProbe::Incompatible {
            version: Some("2026.11.1".into()),
        },
    ] {
        let calls = Calls::new();
        let error = route_scripted(
            vec![DaemonProbe::NotInstalled, second],
            Ok(()),
            &calls,
            Vec::new(),
            Ok(()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            custom_code(&error),
            Some(crate::ipc::ssh::SSH_NODE_INSTALL_FAILED)
        );
        assert_eq!(error.details.as_ref().unwrap()["stage"], "verify");
        assert_eq!(calls.counts(), (2, 1, 0, 0));
    }
}

#[tokio::test]
async fn daemon_target_is_never_installed() {
    let calls = Calls::new();
    route_answering(daemon(), &calls, vec![Ok(1)], Ok(()))
        .await
        .unwrap();
    assert_eq!(calls.counts(), (1, 0, 1, 0));
}

#[test]
fn install_progress_is_visible_only_while_the_entry_lives() {
    assert_eq!(install_progress("host-progress"), None);
    {
        let entry = ProgressEntry("host-progress");
        entry.set("installing");
        assert_eq!(install_progress("host-progress"), Some("installing"));
        entry.set("starting");
        assert_eq!(install_progress("host-progress"), Some("starting"));
    }
    assert_eq!(install_progress("host-progress"), None);
}

#[tokio::test]
async fn daemon_links_without_starting() {
    let calls = Calls::new();
    let linked = route_answering(daemon(), &calls, vec![Ok(7)], Ok(())).await;
    assert_eq!(linked.unwrap(), 7);
    assert_eq!((calls.link.get(), calls.start.get()), (1, 0));
}

#[tokio::test]
async fn absent_daemon_is_started_once_and_relinked() {
    let calls = Calls::new();
    let linked = route_answering(daemon(), &calls, vec![Err(absent()), Ok(9)], Ok(())).await;
    assert_eq!(linked.unwrap(), 9);
    assert_eq!((calls.link.get(), calls.start.get()), (2, 1));
}

#[tokio::test]
async fn absent_daemon_that_stays_absent_is_not_started_twice() {
    let calls = Calls::new();
    let error = route_answering(daemon(), &calls, vec![Err(absent()), Err(absent())], Ok(()))
        .await
        .unwrap_err();
    assert!(is_daemon_absent(&error));
    assert_eq!((calls.link.get(), calls.start.get()), (2, 1));
}

#[tokio::test]
async fn failed_start_is_reported_without_relinking() {
    let calls = Calls::new();
    let error = route_answering(
        daemon(),
        &calls,
        vec![Err(absent())],
        Err(IpcError::internal("service install failed")),
    )
    .await
    .unwrap_err();
    assert_eq!(error.message, "service install failed");
    assert_eq!((calls.link.get(), calls.start.get()), (1, 1));
}

#[tokio::test]
async fn trust_failure_is_not_treated_as_an_absent_daemon() {
    let calls = Calls::new();
    let refused = IpcError::new(IpcErrorCode::Unauthorized, "PAIRED_HOST_WRONG_MACHINE");
    let error = route_answering(daemon(), &calls, vec![Err(refused)], Ok(()))
        .await
        .unwrap_err();
    assert_eq!(error.message, "PAIRED_HOST_WRONG_MACHINE");
    assert_eq!((calls.link.get(), calls.start.get()), (1, 0));
}

/// The old text of an absent daemon is not a signal: only the structured code starts it.
#[tokio::test]
async fn absent_daemon_text_without_its_code_does_not_start_the_daemon() {
    let calls = Calls::new();
    let text_only = IpcError::new(
        IpcErrorCode::Custom("SSH_GRANT_FAILED".into()),
        "SSH command failed (exit 1): HOST_UNAVAILABLE: No daemon is running on this machine",
    );
    route_answering(daemon(), &calls, vec![Err(text_only)], Ok(()))
        .await
        .unwrap_err();
    assert_eq!((calls.link.get(), calls.start.get()), (1, 0));
}

async fn install_answering(probe: DaemonProbe, installs: &Cell<u32>) -> Result<(), IpcError> {
    helper_install_with(
        "host-b",
        || std::future::ready(Ok(probe)),
        || {
            installs.set(installs.get() + 1);
            std::future::ready(Ok(()))
        },
    )
    .await
}

#[tokio::test]
async fn helper_install_is_never_called_on_a_daemon_target() {
    let installs = Cell::new(0);
    let error = install_answering(daemon(), &installs).await.unwrap_err();
    assert_eq!(custom_code(&error), Some(SSH_DAEMON_TARGET));
    assert_eq!(installs.get(), 0);
}

#[tokio::test]
async fn helper_install_is_never_called_on_an_incompatible_target() {
    let installs = Cell::new(0);
    let error = install_answering(DaemonProbe::Incompatible { version: None }, &installs)
        .await
        .unwrap_err();
    assert_eq!(custom_code(&error), Some(SSH_DAEMON_UPGRADE_REQUIRED));
    assert_eq!(installs.get(), 0);
}

#[tokio::test]
async fn helper_install_runs_only_without_ferryx() {
    let installs = Cell::new(0);
    install_answering(DaemonProbe::NotInstalled, &installs)
        .await
        .unwrap();
    assert_eq!(installs.get(), 1);
}

#[tokio::test]
async fn probe_failure_reaches_neither_install_nor_link() {
    let installs = Cell::new(0);
    let error = helper_install_with(
        "host-b",
        || std::future::ready(Err(IpcError::internal("ssh failed"))),
        || {
            installs.set(installs.get() + 1);
            std::future::ready(Ok(()))
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.message, "ssh failed");
    assert_eq!(installs.get(), 0);
}

#[test]
fn require_daemon_maps_each_probe() {
    assert!(require_daemon("host-b", daemon()).is_ok());
    assert_eq!(
        custom_code(&require_daemon("host-b", DaemonProbe::NotInstalled).unwrap_err()),
        Some(SSH_DAEMON_NOT_INSTALLED)
    );
    assert_eq!(
        custom_code(
            &require_daemon("host-b", DaemonProbe::Incompatible { version: None }).unwrap_err()
        ),
        Some(SSH_DAEMON_UPGRADE_REQUIRED)
    );
}

#[test]
fn service_install_command_starts_through_the_target_cli() {
    let sh = service_install_command(RemoteExecutor::Sh);
    assert!(sh.starts_with("sh -c "));
    assert!(sh.contains("\"$c\" service install --json"));
    assert!(!sh.contains("stop") && !sh.contains("restart"));
    let ps = service_install_command(RemoteExecutor::Pwsh);
    assert!(ps.contains("-EncodedCommand"));
}

#[test]
fn derived_request_ids_are_stable_valid_and_purpose_bound() {
    let register = derived_request_id("client-1", "register");
    assert_eq!(register, derived_request_id("client-1", "register"));
    assert_ne!(register, derived_request_id("client-1", "create"));
    assert_ne!(register, derived_request_id("client-2", "register"));
    let parsed = uuid::Uuid::parse_str(&register).unwrap();
    assert_eq!(parsed.get_version_num(), 4);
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
    close_session(&service, &view.host_id, view.generation, &reopened.target)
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

#[test]
fn a_close_answer_counts_as_gone_only_when_nothing_can_still_run() {
    for gone in ["SESSION_NOT_FOUND", "STALE_EPOCH", "SESSION_EXPIRED"] {
        assert!(close_answer_means_gone(gone), "{gone}");
    }
    for running in [
        "PAIRED_HOST_UNAVAILABLE",
        "HOST_UNAVAILABLE",
        "CONTROL_CONFLICT",
        "OPERATION_OUTCOME_UNKNOWN",
        "TIMEOUT",
        "PAIRED_HOST_STALE_GENERATION",
    ] {
        assert!(!close_answer_means_gone(running), "{running}");
    }
}

#[test]
fn helper_drain_rechecks_kept_helpers_later_and_retries_failed_passes() {
    let mut drains = HashMap::new();
    let now = Instant::now();
    assert!(claim_drain(&mut drains, "h", now));
    assert!(!claim_drain(&mut drains, "h", now), "one pass at a time");
    settle_drain(&mut drains, "h", None, now);
    assert!(
        claim_drain(&mut drains, "h", now),
        "a failed pass is retried on the next route"
    );
    settle_drain(&mut drains, "h", Some(true), now);
    assert!(!claim_drain(
        &mut drains,
        "h",
        now + DRAIN_RECHECK_AFTER / 2
    ));
    assert!(claim_drain(&mut drains, "h", now + DRAIN_RECHECK_AFTER));
    settle_drain(&mut drains, "h", Some(false), now);
    assert!(
        !claim_drain(&mut drains, "h", now + DRAIN_RECHECK_AFTER * 10),
        "a pass that kept nothing leaves nothing to drain"
    );
    assert!(claim_drain(&mut drains, "other", now));
}
