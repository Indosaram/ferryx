//! Routes a new SSH session to the target's own Ferryx daemon (todo 4 of
//! `remove-ssh-remote-helper`).
//!
//! The decision is the [`ferryx_ssh::daemon_probe`] result. `Daemon` continues: the desktop
//! pairs with that daemon over an SSH forward and opens the session there as a paired session.
//! `NotInstalled` and `Incompatible` install the desktop's `ferryx-cli` version, or the newest
//! stable release when this build was never published, with no
//! account (`ipc::ssh::install_ferryx_daemon`), start its service, probe again and continue.
//! `service install` never stops a running daemon, so after upgrading the CLI over an older
//! daemon the probe reads the new CLI while that daemon keeps serving; `remote ssh-grant` then
//! reports the two versions and the link fails as `SSH_DAEMON_UPGRADE_REQUIRED` with
//! `{runningVersion, installedVersion}`, leaving the old daemon and its sessions running.
//! Nothing here installs or starts the remote helper. Persisted descriptors that already name a
//! helper location are restored through the helper bridge elsewhere and never reach this module.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::inventory::HostView;
use crate::service::{PairedHostService, ServiceError};
use crate::ssh_forward::SshDaemonIdentity;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_ssh::daemon_probe::DaemonProbe;
use ferryx_ssh::runtime::RemoteExecutor;
use ferryx_ssh::SshHost;

/// The target has no `ferryx-cli` this desktop can drive (todo 5 installs one).
pub const SSH_DAEMON_NOT_INSTALLED: &str = "SSH_DAEMON_NOT_INSTALLED";
/// The target's `ferryx-cli` predates the identity fields and must be upgraded (todo 5).
pub const SSH_DAEMON_UPGRADE_REQUIRED: &str = "SSH_DAEMON_UPGRADE_REQUIRED";

pub fn not_installed_error(host_id: &str) -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(SSH_DAEMON_NOT_INSTALLED.into()),
        format!("Ferryx is not installed on SSH host '{host_id}'"),
    )
    .with_details(serde_json::json!({ "hostId": host_id }))
}

pub fn upgrade_required_error(host_id: &str, version: Option<&str>) -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(SSH_DAEMON_UPGRADE_REQUIRED.into()),
        format!("Ferryx on SSH host '{host_id}' must be upgraded"),
    )
    .with_details(serde_json::json!({ "hostId": host_id, "version": version }))
}

/// Whether a link failure means the target daemon is not running, as opposed to a trust or
/// transport failure: `ferryx-cli remote ssh-grant` exits `SSH_GRANT_EXIT_NO_DAEMON` when
/// nothing listens on the daemon socket, and the link reports that as its error code.
pub fn is_daemon_absent(error: &IpcError) -> bool {
    error.code == IpcErrorCode::Custom(crate::ssh_forward::SSH_DAEMON_NOT_RUNNING.into())
}

/// `Ok` when the probe found an attach-capable daemon; the typed todo 5 refusals otherwise.
pub fn require_daemon(host_id: &str, probe: DaemonProbe) -> Result<(), IpcError> {
    match probe {
        DaemonProbe::Daemon { .. } => Ok(()),
        DaemonProbe::NotInstalled => Err(not_installed_error(host_id)),
        DaemonProbe::Incompatible { version } => {
            Err(upgrade_required_error(host_id, version.as_deref()))
        }
    }
}

/// Resolves the probe into a linked daemon. A target without an attach-capable `ferryx-cli`
/// (`NotInstalled`, or `Incompatible` from an older CLI) gets one `install` and a second probe;
/// a target still without one after that is `SSH_NODE_INSTALL_FAILED` at stage `verify`. The
/// daemon is started once when the first link attempt finds none. `probe`, `install`, `link`
/// and `start_daemon` are seams; production passes the SSH probe, `install_ferryx_daemon`,
/// `link_unpaired_ssh_host` and `ferryx-cli service install`.
pub async fn route_with<T, P, PF, I, IF, L, LF, S, SF>(
    host_id: &str,
    mut probe: P,
    install: I,
    mut link: L,
    start_daemon: S,
) -> Result<T, IpcError>
where
    P: FnMut() -> PF,
    PF: Future<Output = Result<DaemonProbe, IpcError>>,
    I: FnOnce() -> IF,
    IF: Future<Output = Result<(), IpcError>>,
    L: FnMut(SshDaemonIdentity) -> LF,
    LF: Future<Output = Result<T, IpcError>>,
    S: FnOnce() -> SF,
    SF: Future<Output = Result<(), IpcError>>,
{
    let mut found = probe().await?;
    if !matches!(found, DaemonProbe::Daemon { .. }) {
        install().await?;
        found = probe().await?;
    }
    let identity = match found {
        DaemonProbe::NotInstalled => return Err(install_unverified(host_id, None)),
        DaemonProbe::Incompatible { version } => {
            return Err(install_unverified(host_id, version.as_deref()))
        }
        DaemonProbe::Daemon {
            machine_id,
            attach_public_key,
            gateway_port,
            ..
        } => SshDaemonIdentity {
            machine_id,
            attach_public_key,
            gateway_port,
        },
    };
    match link(identity.clone()).await {
        Err(error) if is_daemon_absent(&error) => {
            start_daemon().await?;
            link(identity).await
        }
        result => result,
    }
}

/// The install ran but the target still has no attach-capable `ferryx-cli` on the probe path.
fn install_unverified(host_id: &str, version: Option<&str>) -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(crate::ssh_install::SSH_NODE_INSTALL_FAILED.into()),
        format!("Installing Ferryx on SSH host '{host_id}' did not produce a usable ferryx-cli"),
    )
    .with_details(serde_json::json!({
        "stage": "verify",
        "exitCode": null,
        "stderrTail": "",
        "hostId": host_id,
        "version": version,
    }))
}

/// Install phase (`installing`, `starting`) per SSH host id while an install runs in this
/// process; read by the desktop's "Installing Ferryx" pane state.
static INSTALL_PROGRESS: LazyLock<Mutex<HashMap<String, &'static str>>> =
    LazyLock::new(Default::default);
/// One install at a time per host: panes opened together wait for the first install.
static INSTALL_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// The running install phase for `host_id`, if any.
pub fn install_progress(host_id: &str) -> Option<&'static str> {
    INSTALL_PROGRESS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(host_id)
        .copied()
}

struct ProgressEntry<'a>(&'a str);

impl ProgressEntry<'_> {
    fn set(&self, phase: &'static str) {
        INSTALL_PROGRESS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(self.0.to_string(), phase);
    }
}

impl Drop for ProgressEntry<'_> {
    fn drop(&mut self) {
        INSTALL_PROGRESS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(self.0);
    }
}

/// Installs Ferryx on `host` unless a concurrent route already did while this one waited.
async fn install(host: &SshHost) -> Result<(), IpcError> {
    let lock = INSTALL_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(host.id.clone())
        .or_default()
        .clone();
    let _held = lock.lock().await;
    if matches!(
        ferryx_ssh::daemon_probe::probe(host).await,
        Ok(DaemonProbe::Daemon { .. })
    ) {
        return Ok(());
    }
    let entry = ProgressEntry(&host.id);
    crate::ssh_install::install_ferryx_daemon(host, |phase| entry.set(phase)).await
}

/// Probes `host`, installs Ferryx there when it has none, and pairs with its daemon over an SSH
/// forward. The returned row is the paired host the session is opened on.
pub async fn route(service: &PairedHostService, host: &SshHost) -> Result<HostView, IpcError> {
    let view = route_with(
        &host.id,
        || ferryx_ssh::daemon_probe::probe(host),
        || install(host),
        |identity| async move {
            crate::ssh_forward::link_unpaired_ssh_host(service, host, &identity)
                .await
                .map_err(|error| {
                    if link_error_disproves_probe(&error.code) {
                        ferryx_ssh::daemon_probe::forget(&host.id);
                    }
                    service_error(error)
                })
        },
        || start_daemon(host),
    )
    .await?;
    drain_helpers_once(host);
    Ok(view)
}

/// How long after a pass that kept a helper (occupied, unanswered or still retiring) a later
/// route to the same host may look again.
const DRAIN_RECHECK_AFTER: Duration = Duration::from_secs(10 * 60);

/// Where a host's helper drain stands in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainState {
    Running,
    /// The last pass kept nothing, so nothing is left to drain.
    Done,
    /// The last pass kept a helper; a route from this instant on drains again.
    RecheckAt(Instant),
}

static DRAINS: LazyLock<Mutex<HashMap<String, DrainState>>> = LazyLock::new(Default::default);

/// Claims a drain pass for `host_id` unless one is running, the last one kept nothing, or the
/// last one kept a helper less than [`DRAIN_RECHECK_AFTER`] ago.
fn claim_drain(drains: &mut HashMap<String, DrainState>, host_id: &str, now: Instant) -> bool {
    match drains.get(host_id) {
        Some(DrainState::Running | DrainState::Done) => false,
        Some(DrainState::RecheckAt(at)) if *at > now => false,
        _ => {
            drains.insert(host_id.to_string(), DrainState::Running);
            true
        }
    }
}

/// Cooldown after a failed SSH-forward-triggered drain so a host where command execution is
/// disallowed or broken does not spawn a cold SSH connection on every reconnect.
const DRAIN_FAILURE_COOLDOWN: Duration = Duration::from_secs(120);

/// Records how a pass ended (`None`: it failed; else whether it kept a helper). A failed pass is
/// retried on the next route (or after `failure_cooldown` when supplied), and one that kept a
/// helper after [`DRAIN_RECHECK_AFTER`].
#[cfg(test)]
fn settle_drain(
    drains: &mut HashMap<String, DrainState>,
    host_id: &str,
    kept: Option<bool>,
    now: Instant,
) {
    settle_drain_with_failure_cooldown(drains, host_id, kept, None, now);
}

fn settle_drain_with_failure_cooldown(
    drains: &mut HashMap<String, DrainState>,
    host_id: &str,
    kept: Option<bool>,
    failure_cooldown: Option<Duration>,
    now: Instant,
) {
    match kept {
        None => {
            if let Some(cooldown) = failure_cooldown {
                drains.insert(host_id.to_string(), DrainState::RecheckAt(now + cooldown));
            } else {
                drains.remove(host_id);
            }
        }
        Some(false) => {
            drains.insert(host_id.to_string(), DrainState::Done);
        }
        Some(true) => {
            drains.insert(
                host_id.to_string(),
                DrainState::RecheckAt(now + DRAIN_RECHECK_AFTER),
            );
        }
    }
}

/// Triggers an asynchronous idle-helper drain pass for `host` if a Tokio runtime is active
/// and [`claim_drain`] allows it (throttled per host so repeated reconnects stay cheap, with
/// failure cooldown so forwarding-only keys/broken shells do not spam cold SSH connections).
#[cfg_attr(test, allow(dead_code))]
pub fn trigger_helper_drain(host: &SshHost) {
    if tokio::runtime::Handle::try_current().is_ok() {
        drain_helpers_once_with_failure_cooldown(host, Some(DRAIN_FAILURE_COOLDOWN));
    }
}

/// Once the host is reached through its daemon, retires its old remote helpers that own no
/// session (todo 8), off the session's path. Every route (a new SSH pane, a DAG watch) may start
/// a pass, as [`claim_drain`] allows: helpers a pass kept are looked at again on a route at least
/// [`DRAIN_RECHECK_AFTER`] later, and a failed pass on the next route. A host whose panes are only
/// restored through the helper bridge never routes, so it is drained on its first new SSH pane
/// or DAG watch, not before.
fn drain_helpers_once(host: &SshHost) {
    drain_helpers_once_with_failure_cooldown(host, None);
}

fn drain_helpers_once_with_failure_cooldown(host: &SshHost, failure_cooldown: Option<Duration>) {
    let mut drains = DRAINS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !claim_drain(&mut drains, &host.id, Instant::now()) {
        return;
    }
    drop(drains);
    let host = host.clone();
    ferryx_foundation::task::spawn(async move {
        let result = ferryx_ssh::helper_setup::drain_idle_helpers(&host).await;
        settle_drain_with_failure_cooldown(
            &mut DRAINS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            &host.id,
            result.as_ref().ok().map(|outcome| !outcome.kept.is_empty()),
            failure_cooldown,
            Instant::now(),
        );
        match result {
            Ok(outcome) => tracing::info!(
                host_id = %host.id,
                stopped = ?outcome.stopped,
                removed_roots = ?outcome.removed_roots,
                removed_versions = ?outcome.removed_versions,
                kept = ?outcome.kept,
                "Drained idle remote helpers"
            ),
            Err(error) => {
                tracing::warn!(host_id = %host.id, code = %error.code, "Draining idle remote helpers failed")
            }
        }
    });
}

/// Whether a link failure proves the cached probe identity wrong: the grant named another machine
/// (`SSH_IDENTITY_MISMATCH`) or the forwarded attach reached one (`PAIRED_HOST_WRONG_MACHINE`).
/// The next route must probe again instead of reusing that identity for the cache TTL.
fn link_error_disproves_probe(code: &str) -> bool {
    matches!(code, "SSH_IDENTITY_MISMATCH" | "PAIRED_HOST_WRONG_MACHINE")
}

fn service_error(error: ServiceError) -> IpcError {
    let ipc = IpcError::new(IpcErrorCode::from_code_str(&error.code), error.message);
    match error.details {
        Some(details) => ipc.with_details(*details),
        None => ipc,
    }
}

/// What a new SSH pane asks the target daemon for. Paths are the target's own: `repo_path` is
/// registered as a project there and `cwd_relative` is resolved under it by the target daemon.
pub struct DaemonSessionRequest {
    pub client_request_id: String,
    pub repo_path: String,
    pub cwd_relative: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub startup: ferryx_daemon_client::remote::machine_protocol::Startup,
    /// The SSH machine's shell setting resolved for its platform; only a shell pane carries it.
    pub shell: Option<String>,
}

/// Registers `repo_path` as a project of the target daemon and returns the target's own id for it.
/// The request id derives from `client_request_id`, so a repeat replays the host journal.
pub async fn register_project(
    service: &PairedHostService,
    view: &HostView,
    client_request_id: &str,
    repo_path: String,
) -> Result<String, crate::client::ClientError> {
    use crate::client::{ClientError, MachineClient, Operation, OperationRequest, OperationResult};
    let registered = MachineClient::new()
        .execute(
            service,
            OperationRequest {
                host_id: view.host_id.clone(),
                generation: view.generation,
                operation: Operation::RegisterProject {
                    request: ferryx_daemon_client::remote::machine_protocol::RegisterRequest {
                        request_id: derived_request_id(client_request_id, "register"),
                        repo_path,
                    },
                },
            },
        )
        .await?;
    match registered.result {
        OperationResult::RegisterProject(project) => Ok(project.remote_workspace_id),
        _ => Err(ClientError::local("PAIRED_HOST_INVALID_RESPONSE")),
    }
}

/// Registers the project on the target daemon and creates the session there. Both request ids
/// derive from the client request id, so a retried spawn replays the host journal instead of
/// opening a second PTY.
pub async fn create_session(
    service: &PairedHostService,
    view: &HostView,
    request: DaemonSessionRequest,
) -> Result<ferryx_daemon_client::remote::machine_protocol::Session, IpcError> {
    use crate::client::{MachineClient, Operation, OperationRequest, OperationResult};
    use ferryx_daemon_client::remote::machine_protocol as m;
    let client = MachineClient::new();
    let execute = |operation| {
        client.execute(
            service,
            OperationRequest {
                host_id: view.host_id.clone(),
                generation: view.generation,
                operation,
            },
        )
    };
    let client_error = |error: crate::client::ClientError| {
        crate::client_error_map::map_client_error(
            &error,
            Some(&view.host_id),
            Some(view.generation),
        )
    };
    let unexpected = || IpcError::internal("Paired host returned an unexpected response");
    let remote_workspace_id =
        register_project(service, view, &request.client_request_id, request.repo_path)
            .await
            .map_err(client_error)?;
    let created = execute(Operation::CreateSession {
        request: m::CreateSessionRequest {
            request_id: derived_request_id(&request.client_request_id, "create"),
            workspace_id: remote_workspace_id,
            worktree: None,
            worktree_path: None,
            cols: request.cols,
            rows: request.rows,
            inherit_from_session_id: None,
            cwd_relative: request.cwd_relative,
            startup: request.startup,
            shell: request.shell,
            opener: None,
        },
    })
    .await
    .map_err(client_error)?;
    match created.result {
        OperationResult::CreateSession(session) => Ok(session),
        _ => Err(unexpected()),
    }
}

/// Stops a session on the target daemon. A session that is already gone counts as stopped (see
/// [`close_answer_means_gone`]); any other answer is returned, because the PTY may still be running
/// there. When this desktop's row for the host was forgotten, no stored credential can reach that
/// PTY again, so the close counts as done; when the host was re-paired, the close is retried once
/// under the row's current generation.
pub async fn close_session(
    service: &PairedHostService,
    host_id: &str,
    generation: ferryx_foundation::scoped_contracts::Epoch,
    target: &ferryx_daemon_client::remote::machine_protocol::RemoteTerminalTarget,
    remove_panes: bool,
) -> Result<(), crate::client::ClientError> {
    let request_id = uuid::Uuid::new_v4().to_string();
    close_session_as(
        service,
        host_id,
        generation,
        target,
        remove_panes,
        &request_id,
    )
    .await
}

/// [`close_session`] under a request id the caller keeps, so a resend is the same close.
pub async fn close_session_as(
    service: &PairedHostService,
    host_id: &str,
    generation: ferryx_foundation::scoped_contracts::Epoch,
    target: &ferryx_daemon_client::remote::machine_protocol::RemoteTerminalTarget,
    remove_panes: bool,
    request_id: &str,
) -> Result<(), crate::client::ClientError> {
    let error = match close_once(
        service,
        host_id,
        generation,
        target,
        remove_panes,
        request_id,
    )
    .await
    {
        Err(error) if error.code == "PAIRED_HOST_STALE_GENERATION" => error,
        other => return other,
    };
    let current = service
        .list()
        .await
        .map_err(crate::client::ClientError::from)?
        .into_iter()
        .find(|host| host.host_id == host_id)
        .map(|host| host.generation);
    match current {
        None => Ok(()),
        Some(current) if current != generation => {
            close_once(service, host_id, current, target, remove_panes, request_id).await
        }
        Some(_) => Err(error),
    }
}

/// Whether a session list proves that nothing runs under `session_id`. A partial list may omit a
/// running session, so only a complete one does; the close stays pending otherwise.
fn listing_shows_stopped(
    listed: &ferryx_daemon_client::remote::machine_protocol::Sessions,
    session_id: &str,
) -> Result<(), crate::client::ClientError> {
    use ferryx_daemon_client::remote::machine_protocol::Completeness;
    if listed
        .sessions
        .iter()
        .any(|row| row.running && row.target.session_id == session_id)
    {
        return Err(crate::client::ClientError::local("SESSION_STILL_RUNNING"));
    }
    if listed.completeness != Completeness::Complete {
        return Err(crate::client::ClientError::local(
            "MACHINE_SERVICE_UNAVAILABLE",
        ));
    }
    Ok(())
}

async fn close_once(
    service: &PairedHostService,
    host_id: &str,
    generation: ferryx_foundation::scoped_contracts::Epoch,
    target: &ferryx_daemon_client::remote::machine_protocol::RemoteTerminalTarget,
    remove_panes: bool,
    request_id: &str,
) -> Result<(), crate::client::ClientError> {
    use crate::client::{MachineClient, Operation, OperationRequest, OperationResult};
    use ferryx_daemon_client::daemon::protocol::PANE_CONTINUITY_CAPABILITY;
    // A host without the capability refuses the unknown key, so it gets a bare close.
    // A failed probe says nothing about the host: the close stays unsent.
    let remove_panes = remove_panes && {
        let answer = MachineClient::new()
            .execute(
                service,
                OperationRequest {
                    host_id: host_id.to_string(),
                    generation,
                    operation: Operation::Capabilities,
                },
            )
            .await?;
        matches!(answer.result, OperationResult::Capabilities(capabilities)
            if capabilities.capabilities.iter().any(|name| name == PANE_CONTINUITY_CAPABILITY))
    };
    let result = MachineClient::new()
        .execute(
            service,
            OperationRequest {
                host_id: host_id.to_string(),
                generation,
                operation: Operation::CloseSession {
                    session_id: target.session_id.clone(),
                    request: ferryx_daemon_client::remote::machine_protocol::CloseSessionRequest {
                        request_id: request_id.to_owned(),
                        daemon_epoch: target.daemon_epoch,
                        remove_panes,
                    },
                },
            },
        )
        .await;
    match result {
        Ok(_) => Ok(()),
        // A target refuses a bare close of a session it opened itself with the same answer as a
        // missing one, so only its session list proves that nothing runs under this id.
        Err(error) if error.code == "SESSION_NOT_FOUND" => {
            let listed = MachineClient::new()
                .execute(
                    service,
                    OperationRequest {
                        host_id: host_id.to_string(),
                        generation,
                        operation: Operation::Sessions { workspace_id: None },
                    },
                )
                .await?;
            let OperationResult::Sessions(sessions) = listed.result else {
                return Err(crate::client::ClientError::local(
                    "PAIRED_HOST_INVALID_RESPONSE",
                ));
            };
            listing_shows_stopped(&sessions, &target.session_id)
        }
        Err(error) if close_answer_means_gone(&error.code) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether a failed close proves nothing runs behind the pane any more: the target no longer has
/// the session (`SESSION_NOT_FOUND`), restarted under a new epoch (`STALE_EPOCH`), or holds only
/// an exited record whose process is gone (`SESSION_EXPIRED`).
pub fn close_answer_means_gone(code: &str) -> bool {
    matches!(
        code,
        "SESSION_NOT_FOUND" | "STALE_EPOCH" | "SESSION_EXPIRED"
    )
}

/// What a target daemon says about a session whose paired proxy can no longer attach.
#[derive(Debug, Clone, PartialEq)]
pub enum LostSession {
    /// The target restored the pane as this running session.
    Replaced(Box<ferryx_daemon_client::remote::machine_protocol::Session>),
    /// The target is still restoring it, or could not be asked.
    Pending,
    /// The target runs nothing for it. `target_restores` means the target brings back its own
    /// panes, so no client may resume this one.
    Gone {
        target_restores: bool,
        /// The end a target that restores its panes recorded for this one. A row it still lists,
        /// such as a failed restore, leaves this unset.
        ended: Option<ferryx_daemon_client::terminal::paired_runtime::TargetPaneEnd>,
        /// Why the target could not restore a pane it still lists.
        continuity: Option<ferryx_daemon_client::daemon::protocol::PaneContinuity>,
    },
}

/// The answer for a session the target neither runs nor lists. Without a recorded end the pane
/// may simply have been lost, so it stays on the client's resume path.
fn gone_session(
    capabilities: &[String],
    ended: Option<ferryx_daemon_client::terminal::paired_runtime::TargetPaneEnd>,
) -> LostSession {
    use ferryx_daemon_client::daemon::protocol::PANE_CONTINUITY_CAPABILITY;
    let ended = ended.filter(|_| {
        capabilities
            .iter()
            .any(|name| name == PANE_CONTINUITY_CAPABILITY)
    });
    LostSession::Gone {
        target_restores: ended.is_some(),
        ended,
        continuity: None,
    }
}

/// The row that replaced `lost`, if `sessions` lists one: the id the target named for it, or the
/// row recovered from it. `None` means the list says nothing about the lost session.
pub fn classify_replacement(
    sessions: &ferryx_daemon_client::remote::machine_protocol::Sessions,
    lost: &str,
    named: Option<&str>,
) -> Option<LostSession> {
    use ferryx_daemon_client::daemon::protocol::PaneContinuityState as State;
    let row = sessions.sessions.iter().find(|row| {
        row.target.session_id != lost
            && (named == Some(row.target.session_id.as_str())
                || row
                    .continuity
                    .as_ref()
                    .is_some_and(|c| c.recovered_from.as_deref() == Some(lost)))
    })?;
    if row.running {
        return Some(LostSession::Replaced(Box::new(row.clone())));
    }
    Some(match &row.continuity {
        Some(continuity) if continuity.state == State::Restoring => LostSession::Pending,
        // A pane the target does not restore itself stays on the client's resume path.
        Some(continuity) => LostSession::Gone {
            target_restores: continuity.owned,
            ended: None,
            continuity: Some(continuity.clone()),
        },
        None => LostSession::Gone {
            target_restores: false,
            ended: None,
            continuity: None,
        },
    })
}

/// What the target's list alone says about `lost`. While the target still runs it, the refusal that
/// brought us here is out of date, or says that another device controls it.
fn settled_by_list(
    sessions: &ferryx_daemon_client::remote::machine_protocol::Sessions,
    lost: &ferryx_daemon_client::remote::machine_protocol::RemoteTerminalTarget,
) -> Option<LostSession> {
    if sessions
        .sessions
        .iter()
        .any(|row| row.running && row.target == *lost)
    {
        return Some(LostSession::Pending);
    }
    classify_replacement(sessions, &lost.session_id, None)
}

type SessionList = Option<Arc<ferryx_daemon_client::remote::machine_protocol::Sessions>>;

/// Everything the target lists; `None` when it could not be asked.
pub async fn list_target_sessions(
    service: &PairedHostService,
    host_id: &str,
    generation: ferryx_foundation::scoped_contracts::Epoch,
) -> SessionList {
    use crate::client::{MachineClient, Operation, OperationRequest, OperationResult};
    let request = OperationRequest {
        host_id: host_id.to_owned(),
        generation,
        operation: Operation::Sessions { workspace_id: None },
    };
    match MachineClient::new().execute(service, request).await {
        Ok(listed) => match listed.result {
            OperationResult::Sessions(sessions) => Some(Arc::new(sessions)),
            _ => None,
        },
        Err(_) => None,
    }
}

/// How long one list answers for the panes of a host. A desktop asks for its held panes one after
/// another, every 30 s: long enough for one such round, too short to reach into the next.
const HELD_LIST_TTL: Duration = Duration::from_secs(10);

/// The last list of each host, shared by the panes another device controls there. A host that
/// announces a change is listed again, and one that did not answer is not asked once per pane.
#[derive(Default)]
pub struct HeldSessionLists(Mutex<HeldLists>);

#[derive(Default)]
struct HeldLists {
    changes: u64,
    by_host: HashMap<String, HeldList>,
}

struct HeldList {
    generation: ferryx_foundation::scoped_contracts::Epoch,
    listed_at: tokio::time::Instant,
    sessions: SessionList,
}

impl HeldSessionLists {
    pub async fn get<F: Future<Output = SessionList>>(
        &self,
        host_id: &str,
        generation: ferryx_foundation::scoped_contracts::Epoch,
        list: impl FnOnce() -> F,
    ) -> SessionList {
        let changes = {
            let lists = self.lock();
            if let Some(known) = lists.by_host.get(host_id).filter(|known| {
                known.generation == generation && known.listed_at.elapsed() < HELD_LIST_TTL
            }) {
                return known.sessions.clone();
            }
            lists.changes
        };
        let sessions = list().await;
        let mut lists = self.lock();
        // A change announced meanwhile may be missing from this list.
        if lists.changes == changes {
            lists.by_host.insert(
                host_id.to_owned(),
                HeldList {
                    generation,
                    listed_at: tokio::time::Instant::now(),
                    sessions: sessions.clone(),
                },
            );
        }
        sessions
    }

    /// The host announced that its sessions changed.
    pub fn forget(&self, host_id: &str) {
        let mut lists = self.lock();
        lists.changes += 1;
        lists.by_host.remove(host_id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HeldLists> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Asks the target what became of `lost`, whose attach it refused, given what it lists. Only a
/// session that list does not settle is looked up by itself.
pub async fn locate_lost_session(
    service: &PairedHostService,
    host_id: &str,
    generation: ferryx_foundation::scoped_contracts::Epoch,
    lost: &ferryx_daemon_client::remote::machine_protocol::RemoteTerminalTarget,
    sessions: &ferryx_daemon_client::remote::machine_protocol::Sessions,
) -> LostSession {
    use crate::client::{MachineClient, Operation, OperationRequest, OperationResult};
    use ferryx_daemon_client::remote::machine_protocol as m;
    if let Some(found) = settled_by_list(sessions, lost) {
        return found;
    }
    let client = MachineClient::new();
    let execute = |operation| {
        client.execute(
            service,
            OperationRequest {
                host_id: host_id.to_owned(),
                generation,
                operation,
            },
        )
    };
    use ferryx_daemon_client::terminal::paired_runtime::TargetPaneEnd;
    let mut ended = None;
    // Whether the target's next start can offer the pane again; one that does not say may.
    let mut may_return = true;
    match execute(Operation::Session {
        session_id: lost.session_id.clone(),
        daemon_epoch: lost.daemon_epoch,
    })
    .await
    {
        Ok(described) => match described.result {
            OperationResult::Session(m::SessionDetail::Exited { session, exit }) => {
                may_return = session
                    .continuity
                    .and_then(|continuity| continuity.may_return)
                    .unwrap_or(exit.code != Some(0));
                ended = Some(TargetPaneEnd::Ended)
            }
            OperationResult::Session(m::SessionDetail::Expired { .. }) => {}
            // The target still runs it: the refusal that brought us here is out of date.
            _ => return LostSession::Pending,
        },
        Err(error) => {
            let named = error
                .machine_error
                .as_ref()
                .and_then(|refusal| refusal.details.get("replacementSessionId"))
                .and_then(serde_json::Value::as_str);
            if let Some(named) = named {
                return classify_replacement(sessions, &lost.session_id, Some(named))
                    .unwrap_or(LostSession::Pending);
            }
            if !close_answer_means_gone(&error.code) {
                return LostSession::Pending;
            }
            let detail = |name: &str| {
                error
                    .machine_error
                    .as_ref()
                    .and_then(|refusal| refusal.details.get(name))
            };
            may_return = detail("paneMayReturn")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            ended = match detail("paneEnded").and_then(serde_json::Value::as_str) {
                Some("closed") => Some(TargetPaneEnd::Closed),
                Some("exited") => Some(TargetPaneEnd::Ended),
                _ => None,
            };
        }
    }
    // A recorded end is proof by itself; any other absence needs a complete list.
    if ended.is_none() && sessions.completeness != m::Completeness::Complete {
        return LostSession::Pending;
    }
    let Ok(answered) = execute(Operation::Capabilities).await else {
        return LostSession::Pending;
    };
    let OperationResult::Capabilities(capabilities) = answered.result else {
        return LostSession::Pending;
    };
    let mut gone = gone_session(&capabilities.capabilities, ended);
    if let LostSession::Gone {
        ended: Some(TargetPaneEnd::Ended),
        continuity,
        ..
    } = &mut gone
    {
        *continuity = Some(ferryx_daemon_client::daemon::protocol::PaneContinuity {
            state: ferryx_daemon_client::daemon::protocol::PaneContinuityState::None,
            owned: true,
            recovered_from: None,
            reason: None,
            awaits_tab_in: None,
            unclaimed: false,
            background: false,
            may_return: Some(may_return),
        });
    }
    gone
}

/// A UUID the host journal accepts, stable for one client request and purpose.
pub fn derived_request_id(client_request_id: &str, purpose: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("ssh-daemon-{purpose}\0{client_request_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// Starts the target's daemon through its own `ferryx-cli service install`, which supervises it
/// where the platform can and otherwise starts it detached. It never stops a running daemon.
pub async fn start_daemon(host: &SshHost) -> Result<(), IpcError> {
    let executor = ferryx_ssh::runtime::detect(host).await?.executor;
    let plan = ferryx_ssh::direct::ssh_plan(host, service_install_command(executor), false)?;
    ferryx_ssh::direct::bounded_output(&plan, service_install_budget(executor, host)).await?;
    Ok(())
}

pub fn service_install_command(executor: RemoteExecutor) -> String {
    use ferryx_ssh::daemon_probe::ferryx_cli_locator;
    let script = match executor {
        RemoteExecutor::Sh => format!(
            "{} exec \"$c\" service install --json </dev/null",
            ferryx_cli_locator(executor, "echo 'ferryx-cli not found' >&2; exit 127")
        ),
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => format!(
            "{} & $c service install --json; exit $LASTEXITCODE",
            ferryx_cli_locator(executor, "throw 'ferryx-cli not found'")
        ),
    };
    executor.command(&script)
}

/// `service install` waits up to the daemon's 30 s readiness timeout, on top of the SSH connect
/// and shell start budget the probe uses.
fn service_install_budget(executor: RemoteExecutor, host: &SshHost) -> Duration {
    let base = match executor {
        RemoteExecutor::Sh => 45,
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => 60,
    };
    Duration::from_secs(base + if host.jump_host.is_some() { 10 } else { 0 })
}

#[cfg(test)]
#[path = "daemon_route_tests.rs"]
mod tests;
