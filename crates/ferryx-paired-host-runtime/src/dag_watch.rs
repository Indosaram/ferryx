use std::path::PathBuf;
use std::sync::Arc;

use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle};
use ferryx_daemon_client::daemon::protocol::{DaemonStreamMessage, PairedDagBinding};
use ferryx_daemon_client::paired_host::client::{Operation, OperationRequest, OperationResult};
use ferryx_daemon_client::remote::machine_protocol::RegisterRequest;
use ferryx_dag::ipc_local::{
    register_watcher, unregister_watcher, watcher_generation, DagEvent, DagEventSink,
    DagRunUpdatedPayload, DagWatchFailureCode, DagWatchFailurePayload, DagWatchProjectResponse,
};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::scoped_contracts::RunTarget;

use crate::client_error_map::map_client_error;
use crate::inventory::AuthStatus;
use crate::projects::resolve_stored_project;

/// Paired DAG-watch failures share the SSH watcher's vocabulary and its bounded retry
/// budgets. The structured code always survives in the message; the bucket decides whether
/// the shared budget treats the failure as terminal authorization or retryable transport.
pub fn classify_paired_watch_failure(code: &str, message: &str) -> SshWatchFailureKind {
    let message = message.trim();
    let structured = if message.is_empty() || message == code {
        code.to_string()
    } else {
        format!("{message} ({code})")
    };
    match code {
        "PAIRED_HOST_UNAUTHORIZED"
        | "PAIRED_HOST_NOT_PAIRED"
        | "UNAUTHORIZED"
        | "MACHINE_ACCESS_REQUIRED"
        | "PAIRED_HOST_WRONG_MACHINE" => SshWatchFailureKind::Authentication(structured),
        "PAIRED_HOST_UNAVAILABLE"
        | "PAIRED_HOST_STALE_GENERATION"
        | "PAIRED_PROXY_UNAVAILABLE"
        | "PAIRED_PROXY_MISSING"
        | "PAIRED_HOST_INVALID_RESPONSE"
        | "HOST_UNAVAILABLE"
        | "TIMEOUT"
        | "MACHINE_SERVICE_UNAVAILABLE" => SshWatchFailureKind::Transport(structured),
        _ => SshWatchFailureKind::Other(structured),
    }
}

/// The wire code an `IpcErrorCode` serializes to, so classification and operator-facing
/// messages keep the structured code instead of a Rust debug name.
fn ipc_error_code_text(code: &IpcErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{code:?}"))
}

/// A paired subscribe failure carries its classification either as a paired-specific
/// `IpcErrorCode` or, for codes forwarded from the host, as the code text in the message.
pub fn classify_paired_watch_error(err: &IpcError) -> SshWatchFailureKind {
    let code = ipc_error_code_text(&err.code);
    match err.code {
        IpcErrorCode::PairedProxyUnavailable
        | IpcErrorCode::PairedHostStaleGeneration
        | IpcErrorCode::PairedHostInvalidResponse
        | IpcErrorCode::PairedHostRedirectRejected
        | IpcErrorCode::HostUnavailable
        | IpcErrorCode::Timeout
        | IpcErrorCode::IoError
        | IpcErrorCode::MachineServiceUnavailable => {
            SshWatchFailureKind::Transport(format!("{} ({code})", err.message))
        }
        IpcErrorCode::Unauthorized
        | IpcErrorCode::PermissionDenied
        | IpcErrorCode::MachineAccessRequired => {
            SshWatchFailureKind::Authentication(format!("{} ({code})", err.message))
        }
        _ => {
            let forwarded = err.message.trim();
            if forwarded.starts_with("PAIRED_")
                || forwarded.starts_with("HOST_UNAVAILABLE")
                || forwarded.starts_with("TIMEOUT")
                || forwarded.starts_with("MACHINE_SERVICE_UNAVAILABLE")
            {
                classify_paired_watch_failure(forwarded, forwarded)
            } else {
                classify_ssh_ipc_error(err)
            }
        }
    }
}

/// Bounded-retry state for one DAG watcher, layered on the existing SSH policy so every
/// watcher shares one budget shape.
///
/// It counts CONSECUTIVE failures across every attempt of the loop - host resolution and
/// subscribe alike - and reports at the exact bound. Only a successful subscription or an
/// accepted frame may clear it: a successful host-list lookup proves nothing about the
/// stream, so clearing there would let consecutive subscribe failures retry forever.
struct WatchRetryBudget {
    terminal: u32,
    transport: u32,
    reported: bool,
}

impl WatchRetryBudget {
    fn new() -> Self {
        Self {
            terminal: 0,
            transport: 0,
            reported: false,
        }
    }

    /// Records one failure and yields the payload to report when the bound is first
    /// reached. Later attempts keep retrying and report nothing until a success clears it.
    fn record(
        &mut self,
        cancelled: bool,
        failure: &SshWatchFailureKind,
        host_id: &str,
        project_path: &str,
        generation: u64,
    ) -> Option<DagWatchFailurePayload> {
        match decide_ssh_watch_step(
            cancelled,
            failure,
            self.terminal,
            self.transport,
            host_id,
            project_path,
            Some(generation),
        ) {
            SshWatchDecision::Cancel => None,
            SshWatchDecision::Terminal(payload) => {
                if self.reported {
                    None
                } else {
                    self.reported = true;
                    Some(payload)
                }
            }
            SshWatchDecision::Retry {
                consecutive_terminal_failures,
                consecutive_transport_failures,
            } => {
                self.terminal = consecutive_terminal_failures;
                self.transport = consecutive_transport_failures;
                None
            }
        }
    }

    /// Clears the budget. Only proof that the stream works may call this.
    fn clear(&mut self) {
        self.terminal = 0;
        self.transport = 0;
        self.reported = false;
    }
}

/// Backoff cap for the paired DAG watcher's own host-resolution step, which reads local
/// daemon state and never reaches the relay.
const PAIRED_WATCH_MAX_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(10);

/// Backoff cap once a subscribe attempt reaches the relay. Every attempt allocates a fresh
/// end-to-end session, and the relay admits 30 of those per minute per source address, so a
/// fixed one-second retry keeps that budget empty and refuses unrelated work (a pane spawn)
/// with RATE_LIMITED. Capped below the relay's 60 s window so an idle watcher still recovers.
const PAIRED_WATCH_SUBSCRIBE_MAX_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_secs(30);

/// Cancellable retry sleep, delegated to the shared SSH capability-retry helper so both
/// watchers use one backoff implementation. Returns false when the watcher was cancelled,
/// so no frame and no status can be emitted after an unwatch under this generation.
async fn paired_watch_retry_sleep(
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    retry_delay: &mut tokio::time::Duration,
    max_retry_delay: std::time::Duration,
) -> bool {
    wait_ssh_capability_retry(cancel_rx, retry_delay, max_retry_delay).await
        == SshCapabilityRetryAction::Retry
}

pub async fn watch_paired_project<L: DaemonLifecycle>(
    data_dir: PathBuf,
    workspace_id: String,
    remote_path: String,
    daemon_client: Arc<DaemonClient<L>>,
    sink: DagEventSink,
) -> Result<DagWatchProjectResponse, IpcError> {
    let synthetic_key = format!("paired:{workspace_id}:{remote_path}");

    // The subscription is bound to the paired host that owns this workspace, not to
    // the desktop-side path string. Without a stored paired project there is no
    // authenticated identity to bind, so no watcher is registered at all.
    let lookup_id = workspace_id.clone();
    let stored = run_blocking(move || Ok(resolve_stored_project(&data_dir, &lookup_id)))
        .await?
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::WorkspaceNotFound,
                "Paired daemon project not found. Re-select or re-pair this project.",
            )
        })?;
    let RunTarget::PairedDaemon { host_id } = stored.target.clone() else {
        return Err(IpcError::new(
            IpcErrorCode::WorkspaceNotFound,
            "Project is not a paired daemon project.",
        ));
    };
    let host = daemon_client
        .paired_host_list()
        .await
        .map_err(|e| IpcError::internal(e.code))?
        .into_iter()
        .find(|candidate| candidate.host_id == host_id)
        .ok_or_else(|| {
            IpcError::internal(format!("Paired machine '{host_id}' not found in inventory"))
        })?;
    if host.auth_status != AuthStatus::Paired {
        return Err(IpcError::internal(
            "Machine authorization required for paired host",
        ));
    }
    let binding_host_id = host.host_id.clone();
    let binding_workspace = stored.remote_workspace_id.clone();

    let registration = register_watcher(&synthetic_key);
    let response_generation = registration
        .as_ref()
        .map(|(generation, _)| *generation)
        .or_else(|| watcher_generation(&synthetic_key));

    if let Some((generation, cancel_rx)) = registration {
        tokio::spawn(ferryx_foundation::task::boxed(run_paired_dag_watch(
            sink,
            daemon_client,
            PairedDagWatch {
                workspace_id: workspace_id.clone(),
                remote_path: remote_path.clone(),
                host_id: binding_host_id,
                remote_workspace_id: binding_workspace,
                key: synthetic_key.clone(),
            },
            generation,
            cancel_rx,
        )));
    }

    Ok(DagWatchProjectResponse {
        project_path: synthetic_key,
        generation: response_generation,
        runs: Vec::new(),
        failure: None,
    })
}

/// One paired DAG subscription: the desktop workspace and path it is shown under, and the paired
/// host workspace it is bound to. `key` is the project path the UI watches.
pub struct PairedDagWatch {
    pub workspace_id: String,
    pub remote_path: String,
    pub host_id: String,
    pub remote_workspace_id: String,
    pub key: String,
}

/// Streams a paired host's DAG runs to the UI until the watcher is cancelled. Relay-paired
/// projects and SSH targets that run a Ferryx daemon share it.
pub async fn run_paired_dag_watch<L: DaemonLifecycle>(
    sink: DagEventSink,
    client: Arc<DaemonClient<L>>,
    watch: PairedDagWatch,
    generation: u64,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    let PairedDagWatch {
        workspace_id: ws_id,
        remote_path: rpath,
        host_id: binding_host_id,
        remote_workspace_id: binding_workspace,
        key: watched_key,
    } = watch;
    let mut retry_delay = tokio::time::Duration::from_millis(1000);
    let mut budget = WatchRetryBudget::new();
    'outer: loop {
        if *cancel_rx.borrow() {
            break 'outer;
        }

        // Identity is pinned to (host, remote workspace); the grant generation
        // is re-resolved per attempt because a re-pair rotates it and would
        // otherwise strand this subscription on a retired credential. A host
        // that is gone or no longer machine-granted is not substituted.
        let current = tokio::select! {
            biased;
            _ = cancel_rx.changed() => break 'outer,
            hosts = client.paired_host_list() => hosts,
        };

        // A host-list RPC failure and a listed-but-unauthorized host are both
        // surfaced: retrying them silently left the pane with no badge and no way
        // to learn that the grant or the RPC path itself was broken.
        let resolved: Result<PairedDagBinding, SshWatchFailureKind> = match current {
            Ok(hosts) => match hosts.into_iter().find(|candidate| {
                candidate.host_id == binding_host_id && candidate.auth_status == AuthStatus::Paired
            }) {
                Some(host) => Ok(PairedDagBinding {
                    host_id: binding_host_id.clone(),
                    generation: host.generation,
                    remote_workspace_id: binding_workspace.clone(),
                }),
                None => Err(classify_paired_watch_failure(
                    "PAIRED_HOST_NOT_PAIRED",
                    &format!(
                        "Paired host '{binding_host_id}' is listed but not machine-authorized"
                    ),
                )),
            },
            Err(error) => Err(classify_paired_watch_failure(&error.code, &error.message)),
        };

        let binding = match resolved {
            // A successful lookup is NOT proof of a working stream: it must not
            // clear the budget, or consecutive subscribe failures never accumulate.
            Ok(binding) => binding,
            Err(failure) => {
                tracing::warn!(
                    workspace_id = %ws_id,
                    message = %failure.message(),
                    "Paired DAG watch resolution failed, counting it against the shared budget"
                );
                if let Some(payload) = budget.record(
                    *cancel_rx.borrow(),
                    &failure,
                    &binding_host_id,
                    &watched_key,
                    generation,
                ) {
                    sink(DagEvent::WatchStatus(payload));
                }
                // A bounded transient failure must not kill the watch: keep retrying
                // while the reported failure stays visible to the pane.
                if !paired_watch_retry_sleep(
                    &mut cancel_rx,
                    &mut retry_delay,
                    PAIRED_WATCH_MAX_RETRY_DELAY,
                )
                .await
                {
                    break 'outer;
                }
                continue;
            }
        };

        // Connecting is itself cancellable: an unwatch during the handshake
        // must not be deferred until the subscription completes.
        let attempt = tokio::select! {
            biased;
            _ = cancel_rx.changed() => break 'outer,
            attempt = client.subscribe_dag_bound(&ws_id, &rpath, Some(binding)) => attempt,
        };

        match attempt {
            Ok(mut rx) => {
                // The daemon acknowledges SubscribeDag before it attaches to the paired
                // host, so this Ok means "accepted", not "streaming". Resetting the
                // backoff here made a refused attach retry once per second forever.
                // Only a frame proves the stream works; see the receive arm below.
                let mut saw_frame = false;
                loop {
                    // Biased on cancellation so a queued frame can never be
                    // emitted after unwatch under this watcher generation.
                    tokio::select! {
                        biased;
                        changed = cancel_rx.changed() => {
                            if changed.is_err() || *cancel_rx.borrow() {
                                break 'outer;
                            }
                        }
                        maybe_msg = rx.recv() => {
                            match maybe_msg {
                                Some(msg) => {
                                    // An accepted frame proves the stream works: only
                                    // this clears the budget and the backoff.
                                    if !saw_frame {
                                        saw_frame = true;
                                        retry_delay = std::time::Duration::from_millis(1000);
                                    }
                                    budget.clear();
                                    match msg {
                                        DaemonStreamMessage::DagInventory { runs, .. } => {
                                            let key = watched_key.clone();
                                            for snapshot in runs {
                                                let payload = DagRunUpdatedPayload {
                                                    project_path: key.clone(),
                                                    generation,
                                                    snapshot,
                                                };
                                                sink(DagEvent::RunUpdated(payload));
                                            }
                                        }
                                        DaemonStreamMessage::DagRunUpdated { snapshot, .. } => {
                                            let key = watched_key.clone();
                                            let payload = DagRunUpdatedPayload {
                                                project_path: key,
                                                generation,
                                                snapshot: *snapshot,
                                            };
                                            sink(DagEvent::RunUpdated(payload));
                                        }
                                        _ => {}
                                    }
                                }
                                None => {
                                    if saw_frame {
                                        // A working stream dropped: reconnect promptly.
                                        tracing::info!(workspace_id = %ws_id, "Paired DAG stream disconnected, will reconnect");
                                        retry_delay = std::time::Duration::from_millis(1000);
                                    } else {
                                        // The attach was refused and the daemon closed
                                        // the stream without a frame. Counting it is
                                        // what makes the budget and the backoff bound
                                        // real instead of resetting them per attempt.
                                        tracing::warn!(workspace_id = %ws_id, "Paired DAG stream closed before its first frame");
                                        let failure = SshWatchFailureKind::Transport(
                                            "paired DAG stream closed before its first frame".to_string(),
                                        );
                                        // Recorded unconditionally: an unwatch is
                                        // handled by the biased cancellation arm above,
                                        // which wins before this branch can run.
                                        if let Some(payload) = budget.record(
                                            false,
                                            &failure,
                                            &binding_host_id,
                                            &watched_key,
                                            generation,
                                        ) {
                                            sink(DagEvent::WatchStatus(payload));
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, workspace_id = %ws_id, "Failed to subscribe to paired DAG stream, counting it against the shared budget");
                let failure = classify_paired_watch_error(&error);
                if let Some(payload) = budget.record(
                    *cancel_rx.borrow(),
                    &failure,
                    &binding_host_id,
                    &watched_key,
                    generation,
                ) {
                    sink(DagEvent::WatchStatus(payload));
                }
            }
        }

        if !paired_watch_retry_sleep(
            &mut cancel_rx,
            &mut retry_delay,
            PAIRED_WATCH_SUBSCRIBE_MAX_RETRY_DELAY,
        )
        .await
        {
            break 'outer;
        }
    }

    unregister_watcher(&watched_key, generation);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshWatchFailureKind {
    HelperMissing(String),
    CapabilityMissing(String),
    Authentication(String),
    Transport(String),
    Other(String),
}

impl SshWatchFailureKind {
    pub fn to_code(&self) -> DagWatchFailureCode {
        match self {
            Self::HelperMissing(_) => DagWatchFailureCode::HelperMissing,
            Self::CapabilityMissing(_) => DagWatchFailureCode::CapabilityMissing,
            Self::Authentication(_) => DagWatchFailureCode::Authentication,
            Self::Transport(_) | Self::Other(_) => DagWatchFailureCode::Unavailable,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::HelperMissing(msg)
            | Self::CapabilityMissing(msg)
            | Self::Authentication(msg)
            | Self::Transport(msg)
            | Self::Other(msg) => msg,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshWatchDecision {
    Cancel,
    Retry {
        consecutive_terminal_failures: u32,
        consecutive_transport_failures: u32,
    },
    Terminal(DagWatchFailurePayload),
}

pub const DEFAULT_TERMINAL_FAILURE_BUDGET: u32 = 3;
pub const DEFAULT_TRANSPORT_FAILURE_BUDGET: u32 = 10;

pub fn classify_ssh_ipc_error(err: &IpcError) -> SshWatchFailureKind {
    let stage = err
        .details
        .as_ref()
        .and_then(|d| d.get("stage"))
        .and_then(|s| s.as_str())
        .unwrap_or("");
    let stderr = err
        .details
        .as_ref()
        .and_then(|d| d.get("stderr"))
        .and_then(|s| s.as_str())
        .unwrap_or("");

    if err.code == IpcErrorCode::CliExecutableNotFound {
        return SshWatchFailureKind::HelperMissing(err.message.clone());
    }

    let lower_msg = err.message.to_lowercase();
    let lower_stderr = stderr.to_lowercase();
    if err.code == IpcErrorCode::Unauthorized
        || err.code == IpcErrorCode::PermissionDenied
        || lower_msg.contains("permission denied")
        || lower_msg.contains("authentication failed")
        || lower_msg.contains("host key verification failed")
        || lower_stderr.contains("permission denied")
        || lower_stderr.contains("host key verification failed")
        || lower_stderr.contains("authentication failed")
    {
        return SshWatchFailureKind::Authentication(err.message.clone());
    }

    if stage == "transport"
        || err.code == IpcErrorCode::Timeout
        || err.code == IpcErrorCode::HostUnavailable
        || err.code == IpcErrorCode::IoError
        || lower_msg.contains("connection closed")
        || lower_msg.contains("connection refused")
        || lower_msg.contains("timed out")
        || lower_msg.contains("ssh operation timed out")
    {
        return SshWatchFailureKind::Transport(err.message.clone());
    }

    SshWatchFailureKind::Other(err.message.clone())
}

pub fn decide_ssh_watch_step(
    cancelled: bool,
    failure: &SshWatchFailureKind,
    consecutive_terminal_failures: u32,
    consecutive_transport_failures: u32,
    host_id: &str,
    project_path: &str,
    generation: Option<u64>,
) -> SshWatchDecision {
    decide_ssh_watch_step_with_budget(
        cancelled,
        failure,
        consecutive_terminal_failures,
        consecutive_transport_failures,
        SshWatchTarget {
            host_id,
            project_path,
            generation,
        },
        SshWatchBudget {
            terminal: DEFAULT_TERMINAL_FAILURE_BUDGET,
            transport: DEFAULT_TRANSPORT_FAILURE_BUDGET,
        },
    )
}

pub struct SshWatchBudget {
    pub terminal: u32,
    pub transport: u32,
}

pub struct SshWatchTarget<'a> {
    pub host_id: &'a str,
    pub project_path: &'a str,
    pub generation: Option<u64>,
}

pub fn decide_ssh_watch_step_with_budget(
    cancelled: bool,
    failure: &SshWatchFailureKind,
    consecutive_terminal_failures: u32,
    consecutive_transport_failures: u32,
    target: SshWatchTarget<'_>,
    budget: SshWatchBudget,
) -> SshWatchDecision {
    let SshWatchTarget {
        host_id,
        project_path,
        generation,
    } = target;
    let SshWatchBudget {
        terminal: terminal_budget,
        transport: transport_budget,
    } = budget;
    if cancelled {
        return SshWatchDecision::Cancel;
    }

    match failure {
        SshWatchFailureKind::HelperMissing(msg)
        | SshWatchFailureKind::CapabilityMissing(msg)
        | SshWatchFailureKind::Authentication(msg) => {
            let next_terminal = consecutive_terminal_failures + 1;
            if next_terminal >= terminal_budget {
                SshWatchDecision::Terminal(DagWatchFailurePayload {
                    project_path: project_path.to_string(),
                    host_id: host_id.to_string(),
                    code: failure.to_code(),
                    message: msg.clone(),
                    generation,
                })
            } else {
                SshWatchDecision::Retry {
                    consecutive_terminal_failures: next_terminal,
                    consecutive_transport_failures: 0,
                }
            }
        }
        SshWatchFailureKind::Transport(msg) => {
            let next_transport = consecutive_transport_failures + 1;
            if next_transport >= transport_budget {
                SshWatchDecision::Terminal(DagWatchFailurePayload {
                    project_path: project_path.to_string(),
                    host_id: host_id.to_string(),
                    code: DagWatchFailureCode::Unavailable,
                    message: format!(
                        "Repeated transport failure ({next_transport} attempts): {msg}"
                    ),
                    generation,
                })
            } else {
                SshWatchDecision::Retry {
                    consecutive_terminal_failures: 0,
                    consecutive_transport_failures: next_transport,
                }
            }
        }
        SshWatchFailureKind::Other(msg) => {
            let next_transport = consecutive_transport_failures + 1;
            if next_transport >= transport_budget {
                SshWatchDecision::Terminal(DagWatchFailurePayload {
                    project_path: project_path.to_string(),
                    host_id: host_id.to_string(),
                    code: DagWatchFailureCode::Unavailable,
                    message: msg.clone(),
                    generation,
                })
            } else {
                SshWatchDecision::Retry {
                    consecutive_terminal_failures: 0,
                    consecutive_transport_failures: next_transport,
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshCapabilityRetryAction {
    Retry,
    Cancel,
}

pub async fn wait_ssh_capability_retry(
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    retry_delay: &mut tokio::time::Duration,
    max_retry_delay: tokio::time::Duration,
) -> SshCapabilityRetryAction {
    if *cancel_rx.borrow() {
        return SshCapabilityRetryAction::Cancel;
    }
    tokio::select! {
        biased;
        changed = cancel_rx.changed() => {
            if changed.is_err() || *cancel_rx.borrow() {
                return SshCapabilityRetryAction::Cancel;
            }
        }
        _ = tokio::time::sleep(*retry_delay) => {}
    }
    *retry_delay = std::cmp::min(*retry_delay * 2, max_retry_delay);
    SshCapabilityRetryAction::Retry
}

/// Watches the DAG runs of an SSH project. The SSH host's own Ferryx daemon owns that journal, so
/// the host is paired over SSH and its runs stream exactly as a paired project's do, under the
/// `ssh:` key the UI watches.
pub async fn watch_ssh_project<L: DaemonLifecycle>(
    ssh_store_path: PathBuf,
    workspace_id: String,
    remote_path: String,
    daemon_client: Arc<DaemonClient<L>>,
    sink: DagEventSink,
) -> Result<DagWatchProjectResponse, IpcError> {
    let synthetic_key = format!("ssh:{workspace_id}:{remote_path}");
    let lookup = workspace_id.clone();
    let (project, host) =
        run_blocking(move || ferryx_ssh::projects::resolve(&ssh_store_path, &lookup)).await?;
    let view = daemon_client.paired_host_ssh_route(host).await?;
    let registered = daemon_client
        .paired_host_operation(OperationRequest {
            host_id: view.host_id.clone(),
            generation: view.generation,
            operation: Operation::RegisterProject {
                request: RegisterRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    repo_path: project.repo_root,
                },
            },
        })
        .await
        .map_err(|error| map_client_error(&error, Some(&view.host_id), Some(view.generation)))?;
    let OperationResult::RegisterProject(registered) = registered.result else {
        return Err(IpcError::internal(
            "Paired host returned an unexpected response",
        ));
    };

    let registration = register_watcher(&synthetic_key);
    let response_generation = registration
        .as_ref()
        .map(|(generation, _)| *generation)
        .or_else(|| watcher_generation(&synthetic_key));
    if let Some((generation, cancel_rx)) = registration {
        tokio::spawn(ferryx_foundation::task::boxed(run_paired_dag_watch(
            sink,
            daemon_client,
            PairedDagWatch {
                workspace_id: workspace_id.clone(),
                remote_path: remote_path.clone(),
                host_id: view.host_id,
                remote_workspace_id: registered.remote_workspace_id,
                key: synthetic_key.clone(),
            },
            generation,
            cancel_rx,
        )));
    }

    Ok(DagWatchProjectResponse {
        project_path: synthetic_key,
        generation: response_generation,
        runs: Vec::new(),
        failure: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_ssh_capability_retry_wait_backs_off_and_doubles_delay() {
        tokio::time::pause();

        let (_cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let mut retry_delay = tokio::time::Duration::from_millis(1500);
        let max_retry_delay = tokio::time::Duration::from_secs(10);

        // Iteration 1: 1500ms delay -> advances virtual time by at least 1500ms, doubles to 3000ms
        let start = tokio::time::Instant::now();
        let action =
            wait_ssh_capability_retry(&mut cancel_rx, &mut retry_delay, max_retry_delay).await;
        assert_eq!(action, SshCapabilityRetryAction::Retry);
        assert!(start.elapsed() >= tokio::time::Duration::from_millis(1500));
        assert!(start.elapsed() < tokio::time::Duration::from_millis(1600));
        assert_eq!(retry_delay, tokio::time::Duration::from_millis(3000));

        // Iteration 2: 3000ms delay -> advances virtual time by at least 3000ms, doubles to 6000ms
        let start = tokio::time::Instant::now();
        let action =
            wait_ssh_capability_retry(&mut cancel_rx, &mut retry_delay, max_retry_delay).await;
        assert_eq!(action, SshCapabilityRetryAction::Retry);
        assert!(start.elapsed() >= tokio::time::Duration::from_millis(3000));
        assert!(start.elapsed() < tokio::time::Duration::from_millis(3100));
        assert_eq!(retry_delay, tokio::time::Duration::from_millis(6000));

        // Iteration 3: 6000ms delay -> advances virtual time by at least 6000ms, capped at 10000ms
        let start = tokio::time::Instant::now();
        let action =
            wait_ssh_capability_retry(&mut cancel_rx, &mut retry_delay, max_retry_delay).await;
        assert_eq!(action, SshCapabilityRetryAction::Retry);
        assert!(start.elapsed() >= tokio::time::Duration::from_millis(6000));
        assert!(start.elapsed() < tokio::time::Duration::from_millis(6100));
        assert_eq!(retry_delay, tokio::time::Duration::from_secs(10));
    }

    #[tokio::test]
    async fn test_ssh_capability_retry_wait_cancels_in_flight() {
        use std::future::Future;
        tokio::time::pause();

        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let mut retry_delay = tokio::time::Duration::from_secs(30);
        let max_retry_delay = tokio::time::Duration::from_secs(60);

        let mut fut = std::pin::pin!(wait_ssh_capability_retry(
            &mut cancel_rx,
            &mut retry_delay,
            max_retry_delay
        ));

        // Poll once to enter Pending state (sleeping)
        std::future::poll_fn(|cx| {
            assert!(fut.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;

        // In-flight signal arrives while sleeping
        cancel_tx.send(true).expect("send cancel");

        // Second poll resolves immediately to Cancel with zero virtual time elapsed
        let start = tokio::time::Instant::now();
        let action = std::future::poll_fn(|cx| fut.as_mut().poll(cx)).await;
        assert_eq!(action, SshCapabilityRetryAction::Cancel);
        assert_eq!(start.elapsed(), tokio::time::Duration::ZERO);
    }

    #[tokio::test]
    async fn test_ssh_capability_retry_wait_cancels_if_already_signaled() {
        let (_cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(true);
        let mut retry_delay = tokio::time::Duration::from_secs(30);
        let max_retry_delay = tokio::time::Duration::from_secs(60);

        let action =
            wait_ssh_capability_retry(&mut cancel_rx, &mut retry_delay, max_retry_delay).await;
        assert_eq!(action, SshCapabilityRetryAction::Cancel);
    }

    #[test]
    fn test_ssh_watch_decision_helper_missing_becomes_terminal_after_budget() {
        // Given: a helper missing failure on an SSH host
        let host_id = "test-host-1";
        let project_path = "ssh:ws-1:/remote/repo";
        let failure = SshWatchFailureKind::HelperMissing(
            "Remote helper binary is not installed at '/home/user/.ferryx/bin/ferryx-remote-helper'.".into(),
        );

        // Attempt 1: not terminal, retries
        let step1 = decide_ssh_watch_step(false, &failure, 0, 0, host_id, project_path, Some(42));
        assert_eq!(
            step1,
            SshWatchDecision::Retry {
                consecutive_terminal_failures: 1,
                consecutive_transport_failures: 0,
            }
        );

        // Attempt 2: not terminal, retries
        let step2 = decide_ssh_watch_step(false, &failure, 1, 0, host_id, project_path, Some(42));
        assert_eq!(
            step2,
            SshWatchDecision::Retry {
                consecutive_terminal_failures: 2,
                consecutive_transport_failures: 0,
            }
        );

        // Attempt 3: terminal budget (3) reached -> becomes terminal
        let step3 = decide_ssh_watch_step(false, &failure, 2, 0, host_id, project_path, Some(42));
        match step3 {
            SshWatchDecision::Terminal(payload) => {
                assert_eq!(payload.code, DagWatchFailureCode::HelperMissing);
                assert_eq!(payload.host_id, host_id);
                assert_eq!(payload.project_path, project_path);
                assert_eq!(payload.generation, Some(42));
                let json = serde_json::to_string_pretty(&payload).unwrap();
                println!("STRUCTURED PAYLOAD [helper_missing]:\n{json}");
            }
            other => panic!("Expected Terminal decision, got: {:?}", other),
        }
    }

    #[test]
    fn test_ssh_watch_decision_capability_missing_is_terminal() {
        // Given: helper connects but does not advertise dagSubscribeV1
        let host_id = "test-host-macos";
        let project_path = "ssh:ws-2:/remote/repo";
        let failure = SshWatchFailureKind::CapabilityMissing(
            "SSH helper does not advertise dagSubscribeV1 capability".into(),
        );

        // When: consecutive attempts reach terminal budget (3 attempts)
        let decision =
            decide_ssh_watch_step(false, &failure, 2, 0, host_id, project_path, Some(10));

        // Then: it surfaces structured capability_missing failure
        match decision {
            SshWatchDecision::Terminal(payload) => {
                assert_eq!(payload.code, DagWatchFailureCode::CapabilityMissing);
                assert_eq!(payload.host_id, host_id);
                assert_eq!(payload.project_path, project_path);
                assert_eq!(payload.generation, Some(10));
                let json = serde_json::to_string_pretty(&payload).unwrap();
                println!("STRUCTURED PAYLOAD [capability_missing]:\n{json}");
            }
            other => panic!(
                "Expected Terminal decision for capability_missing, got: {:?}",
                other
            ),
        }
    }

    #[test]
    fn test_ssh_watch_decision_plain_transport_failure_is_not_terminal() {
        // Given: a plain transport failure (e.g. transient connection drop or timeout)
        let host_id = "test-host-transient";
        let project_path = "ssh:ws-3:/remote/repo";
        let failure = SshWatchFailureKind::Transport("Connection timed out".into());

        // When: plain transport failure occurs on attempt 1, 2, or 3
        for attempt in 0..3 {
            let decision =
                decide_ssh_watch_step(false, &failure, 0, attempt, host_id, project_path, Some(1));
            // Then: plain transport failure must NOT be terminal, it must continue retrying
            assert_eq!(
                decision,
                SshWatchDecision::Retry {
                    consecutive_terminal_failures: 0,
                    consecutive_transport_failures: attempt + 1,
                }
            );
        }
    }

    #[test]
    fn test_ssh_watch_decision_cancellation_still_wins() {
        // Given: watcher was cancelled (unwatched)
        let host_id = "test-host-cancel";
        let project_path = "ssh:ws-4:/remote/repo";

        // When: cancellation flag is set, even if a terminal failure condition exists
        let failure1 = SshWatchFailureKind::HelperMissing("Missing helper".into());
        let decision1 = decide_ssh_watch_step(true, &failure1, 5, 0, host_id, project_path, None);
        assert_eq!(decision1, SshWatchDecision::Cancel);

        let failure2 = SshWatchFailureKind::CapabilityMissing("No capability".into());
        let decision2 = decide_ssh_watch_step(true, &failure2, 5, 0, host_id, project_path, None);
        assert_eq!(decision2, SshWatchDecision::Cancel);

        let failure3 = SshWatchFailureKind::Transport("Connection reset".into());
        let decision3 = decide_ssh_watch_step(true, &failure3, 0, 5, host_id, project_path, None);
        assert_eq!(decision3, SshWatchDecision::Cancel);
    }

    #[test]
    fn test_classify_ssh_ipc_errors() {
        // Helper missing by code
        let err_missing = IpcError::new(IpcErrorCode::CliExecutableNotFound, "not found");
        assert_eq!(
            classify_ssh_ipc_error(&err_missing),
            SshWatchFailureKind::HelperMissing("not found".into())
        );

        // Authentication by code
        let err_auth = IpcError::new(IpcErrorCode::Unauthorized, "access denied");
        assert_eq!(
            classify_ssh_ipc_error(&err_auth),
            SshWatchFailureKind::Authentication("access denied".into())
        );

        // Authentication by message
        let err_auth_msg = IpcError::new(IpcErrorCode::IoError, "Permission denied (publickey)");
        assert_eq!(
            classify_ssh_ipc_error(&err_auth_msg),
            SshWatchFailureKind::Authentication("Permission denied (publickey)".into())
        );

        // Transport by stage
        let err_trans = IpcError::new(IpcErrorCode::IoError, "timed out")
            .with_details(serde_json::json!({"stage": "transport"}));
        assert_eq!(
            classify_ssh_ipc_error(&err_trans),
            SshWatchFailureKind::Transport("timed out".into())
        );
    }

    #[test]
    fn test_paired_watch_classifies_and_bounds_terminal_and_transport_failures() {
        let host_id = "paired-host-1";
        let project_path = "paired:ws-9:/remote/repo";

        let host_failure = classify_paired_watch_failure(
            "PAIRED_HOST_UNAVAILABLE",
            "Paired host list unavailable",
        );
        assert!(matches!(host_failure, SshWatchFailureKind::Transport(_)));
        assert!(host_failure.message().contains("PAIRED_HOST_UNAVAILABLE"));

        let grant_failure =
            classify_paired_watch_failure("PAIRED_HOST_UNAUTHORIZED", "grant revoked");
        assert!(matches!(
            grant_failure,
            SshWatchFailureKind::Authentication(_)
        ));
        assert!(grant_failure.message().contains("PAIRED_HOST_UNAUTHORIZED"));

        // Authorization-class failures report at the exact bound, not before it.
        let mut budget = WatchRetryBudget::new();
        for expected in 1..DEFAULT_TERMINAL_FAILURE_BUDGET {
            assert!(budget
                .record(false, &grant_failure, host_id, project_path, 11)
                .is_none());
            assert_eq!(budget.terminal, expected);
        }
        let payload = budget
            .record(false, &grant_failure, host_id, project_path, 11)
            .expect("the authorization bound must report exactly once");
        assert_eq!(payload.code, DagWatchFailureCode::Authentication);
        assert_eq!(payload.project_path, project_path);
        assert_eq!(payload.host_id, host_id);
        assert_eq!(payload.generation, Some(11));

        // Cancellation reports nothing, whatever the counters hold.
        assert!(budget
            .record(true, &grant_failure, host_id, project_path, 11)
            .is_none());
    }

    /// A subscribe that the daemon acknowledges and then refuses allocates a fresh relay
    /// session per attempt. At a fixed one-second delay that kept the relay's 30-per-minute
    /// admission budget empty and refused unrelated work with RATE_LIMITED, so the delay must
    /// escalate and be capped below the relay window instead of resetting per attempt.
    #[tokio::test]
    async fn test_paired_watch_subscribe_backoff_escalates_to_its_cap() {
        tokio::time::pause();
        let cap = PAIRED_WATCH_SUBSCRIBE_MAX_RETRY_DELAY;
        let (_cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let mut delay = tokio::time::Duration::from_millis(1000);
        let mut steps = Vec::new();
        for _ in 0..6 {
            assert!(paired_watch_retry_sleep(&mut cancel_rx, &mut delay, cap).await);
            steps.push(delay);
        }
        // 1s -> 2s -> 4s -> 8s -> 16s -> 30s (capped), never back to one second.
        assert_eq!(steps[0], tokio::time::Duration::from_millis(2000));
        assert_eq!(steps[1], tokio::time::Duration::from_millis(4000));
        assert_eq!(steps[2], tokio::time::Duration::from_millis(8000));
        assert_eq!(steps[3], tokio::time::Duration::from_millis(16000));
        assert_eq!(steps[4], cap);
        assert_eq!(steps[5], cap);
        // The cap stays inside the relay's 60s admission window, so an idle watcher recovers.
        assert!(cap <= std::time::Duration::from_secs(60));
    }

    /// Six refused attempts at the observed cadence must not spend the relay's per-minute
    /// admission budget; the old fixed 1s loop spent 60 of them.
    #[tokio::test]
    async fn test_paired_watch_subscribe_backoff_spends_at_most_six_attempts_per_minute() {
        tokio::time::pause();
        let cap = PAIRED_WATCH_SUBSCRIBE_MAX_RETRY_DELAY;
        let (_cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let mut delay = tokio::time::Duration::from_millis(1000);
        let started = tokio::time::Instant::now();
        let mut attempts = 0u32;
        // Each iteration is one refused attempt followed by its retry sleep.
        while started.elapsed() < tokio::time::Duration::from_secs(60) && attempts < 100 {
            attempts += 1;
            if !paired_watch_retry_sleep(&mut cancel_rx, &mut delay, cap).await {
                break;
            }
        }
        assert!(
            attempts <= 6,
            "escalating backoff must stay under the relay's 30/min admission budget, got {attempts}"
        );
    }

    /// The daemon acknowledges `SubscribeDag` before attaching, so a closed stream with no
    /// frame is a failed attach. It must count against the budget, otherwise the counters and
    /// the terminal report can never be reached.
    #[test]
    fn test_paired_watch_counts_a_stream_closed_before_its_first_frame() {
        let host_id = "paired-host-3";
        let project_path = "paired:ws-7:/repo";
        let closed_early = SshWatchFailureKind::Transport(
            "paired DAG stream closed before its first frame".to_string(),
        );
        assert!(matches!(closed_early, SshWatchFailureKind::Transport(_)));

        let mut budget = WatchRetryBudget::new();
        for expected in 1..DEFAULT_TRANSPORT_FAILURE_BUDGET {
            assert!(budget
                .record(false, &closed_early, host_id, project_path, 5)
                .is_none());
            assert_eq!(budget.transport, expected);
        }
        let payload = budget
            .record(false, &closed_early, host_id, project_path, 5)
            .expect("a stream refused before its first frame must reach the transport bound");
        assert_eq!(payload.code, DagWatchFailureCode::Unavailable);
        assert_eq!(payload.generation, Some(5));
    }

    #[test]
    fn test_paired_watch_budget_survives_successful_host_lookups() {
        let host_id = "paired-host-2";
        let project_path = "paired:ws-5:/repo";
        let lookup_failure =
            classify_paired_watch_failure("PAIRED_HOST_UNAVAILABLE", "host list unavailable");
        let subscribe_failure = classify_paired_watch_error(&IpcError::new(
            IpcErrorCode::PairedProxyUnavailable,
            "paired proxy missing",
        ));

        let mut budget = WatchRetryBudget::new();
        // Attempt 1: the host-list lookup itself fails and counts once.
        assert!(budget
            .record(false, &lookup_failure, host_id, project_path, 3)
            .is_none());
        assert_eq!(budget.transport, 1);

        // Attempt 2: the lookup succeeds, so the subscription is attempted and fails. A
        // successful lookup proves nothing about the stream and must not reset the count.
        assert!(budget
            .record(false, &subscribe_failure, host_id, project_path, 3)
            .is_none());
        assert_eq!(budget.transport, 2);

        // Repeated subscribe failures accumulate to the exact transport bound.
        for expected in 3..DEFAULT_TRANSPORT_FAILURE_BUDGET {
            assert!(budget
                .record(false, &subscribe_failure, host_id, project_path, 3)
                .is_none());
            assert_eq!(budget.transport, expected);
        }
        let payload = budget
            .record(false, &subscribe_failure, host_id, project_path, 3)
            .expect("the transport bound must report exactly once");
        assert_eq!(payload.code, DagWatchFailureCode::Unavailable);
        assert_eq!(payload.project_path, project_path);
        assert_eq!(payload.host_id, host_id);
        assert_eq!(payload.generation, Some(3));

        // The watcher keeps retrying after the report: it reports once, never per attempt.
        assert!(budget
            .record(false, &subscribe_failure, host_id, project_path, 3)
            .is_none());

        // Only an accepted subscription or frame clears the budget.
        budget.clear();
        assert_eq!(budget.transport, 0);
        assert!(!budget.reported);
        assert!(budget
            .record(false, &subscribe_failure, host_id, project_path, 3)
            .is_none());
        assert_eq!(budget.transport, 1);
    }

    #[test]
    fn test_paired_failed_subscribe_classification_preserves_codes() {
        // A paired attach refused by the host keeps its classification.
        let proxy = IpcError::new(IpcErrorCode::PairedProxyUnavailable, "paired proxy missing");
        let failure = classify_paired_watch_error(&proxy);
        assert!(matches!(failure, SshWatchFailureKind::Transport(_)));
        assert!(failure.message().contains("PAIRED_PROXY_UNAVAILABLE"));

        // A code forwarded from the host survives verbatim in the structured failure.
        let forwarded = IpcError::new(IpcErrorCode::InternalError, "PAIRED_PROXY_MISSING");
        let forwarded_failure = classify_paired_watch_error(&forwarded);
        assert!(matches!(
            forwarded_failure,
            SshWatchFailureKind::Transport(_)
        ));
        assert_eq!(forwarded_failure.message(), "PAIRED_PROXY_MISSING");

        // An unauthorized attach is authorization-class, not transport-class.
        let unauthorized = IpcError::new(IpcErrorCode::Unauthorized, "token rejected");
        assert!(matches!(
            classify_paired_watch_error(&unauthorized),
            SshWatchFailureKind::Authentication(_)
        ));
    }
}
