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
    link: Cell<u32>,
    start: Cell<u32>,
}

impl Calls {
    fn new() -> Self {
        Self {
            link: Cell::new(0),
            start: Cell::new(0),
        }
    }
}

async fn route_answering(
    probe: DaemonProbe,
    calls: &Calls,
    link_results: Vec<Result<u32, IpcError>>,
    start_result: Result<(), IpcError>,
) -> Result<u32, IpcError> {
    let results = std::cell::RefCell::new(link_results.into_iter());
    route_with(
        "host-b",
        || std::future::ready(Ok(probe)),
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

#[tokio::test]
async fn not_installed_never_links_or_starts() {
    let calls = Calls::new();
    let error = route_answering(DaemonProbe::NotInstalled, &calls, Vec::new(), Ok(()))
        .await
        .unwrap_err();
    assert_eq!(custom_code(&error), Some(SSH_DAEMON_NOT_INSTALLED));
    assert_eq!((calls.link.get(), calls.start.get()), (0, 0));
}

#[tokio::test]
async fn incompatible_is_an_upgrade_and_never_links_or_starts() {
    let calls = Calls::new();
    let error = route_answering(
        DaemonProbe::Incompatible {
            version: Some("2026.11.1".into()),
        },
        &calls,
        Vec::new(),
        Ok(()),
    )
    .await
    .unwrap_err();
    assert_eq!(custom_code(&error), Some(SSH_DAEMON_UPGRADE_REQUIRED));
    assert_eq!(error.details.as_ref().unwrap()["version"], "2026.11.1");
    assert_eq!((calls.link.get(), calls.start.get()), (0, 0));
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
