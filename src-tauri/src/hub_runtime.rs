//! Starts the always-on hub inside `ferryx-cli --daemon` and serves `ferryx-cli mcp`.
//!
//! The hub is not constructed by `DaemonServer::new`, so unit tests that build a daemon
//! do not open its database or a chat socket. Supervisor writes go through agent control,
//! which uses the shared reference-chat input queue and refuses a pane a person just typed in.
use std::sync::Arc;

pub(crate) mod holder_link;

use async_trait::async_trait;
use ferryx_hub::agent_control::{AgentControl, AgentOp, TaskLauncher};
use ferryx_hub::sessions::watch::Observation;
use ferryx_hub::{Hub, HubConfig, HubError};
use serde_json::{json, Value};

use crate::agent_control::{AgentControlOp, AgentControlState};
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::daemon::server::DaemonServer;
use crate::remote::state::RemoteGatewayState;
use crate::remote::reference_chat::types::{ReferencePart, ReferencePromptAnswer, ReferenceTurn};

mod setup;
mod seed;
mod omo_memory;
pub use setup::{
    agent_memory_block, supervisor_adopt_all, supervisor_setup, supervisor_setup_run, supervisor_setup_status, SetupError, SetupProject,
    SetupRunRequest, SLACK_TEAM_UNRESOLVED,
};

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorSetup`.
pub const SUPERVISOR_SETUP_CAPABILITY: &str = "supervisorSetupV1";

/// Maps a hub operation onto the daemon's agent-control request.
/// The request id is the one the caller supplied. A lost answer is not given a new id.
pub fn to_agent_control_op(op: &AgentOp) -> Result<AgentControlOp, String> {
    Ok(match op {
        AgentOp::List => AgentControlOp::List,
        AgentOp::Read { session_id } => AgentControlOp::Read { session_id: session_id.clone() },
        AgentOp::Send { session_id, text, request_id } => AgentControlOp::Send {
            session_id: session_id.clone(),
            text: text.clone(),
            request_id: Some(request_id.clone()),
        },
        AgentOp::Answer { session_id, prompt_id, screen_revision, answer, request_id } => {
            let answer: ReferencePromptAnswer = serde_json::from_value(answer.clone())
                .map_err(|error| format!("answer: {error}"))?;
            if !answer.is_single_choice() {
                return Err("an answer must be exactly one of optionIndex, optionIndices, or customText".into());
            }
            AgentControlOp::Answer {
                session_id: session_id.clone(),
                prompt_id: prompt_id.clone(),
                screen_revision: screen_revision.clone(),
                answer,
                request_id: Some(request_id.clone()),
            }
        }
        AgentOp::Stop { session_id, request_id } => AgentControlOp::Stop {
            session_id: session_id.clone(),
            request_id: Some(request_id.clone()),
        },
        AgentOp::Wait { session_id, until, instance, after_revision, after, timeout_ms } => AgentControlOp::Wait {
            session_id: session_id.clone(),
            until: until.clone(),
            instance: instance.clone(),
            after_revision: after_revision.clone(),
            after: *after,
            timeout_ms: *timeout_ms,
        },
        AgentOp::Events { instance, after } => AgentControlOp::Events { instance: instance.clone(), after: *after },
    })
}

/// Text lines from a ferryx transcript parser. Callers that only have a screen use the
/// screen-revision diff in `ferryx_hub::sessions::external` instead.
pub fn history_lines(agent: &str, transcript: &str) -> Vec<String> {
    let turns = match agent {
        "claude" => crate::remote::reference_chat::history_claude::parse_claude_transcript(transcript).unwrap_or_default(),
        "codex" => crate::remote::reference_chat::history_parse::parse_codex_transcript(transcript),
        "omo" => {
            let mut titles = std::collections::HashMap::new();
            crate::remote::reference_chat::history_omo::parse_omo_transcript(transcript, 40, false, &mut titles)
        }
        _ => Vec::new(),
    };
    lines_of(&turns)
}

fn lines_of(turns: &[ReferenceTurn]) -> Vec<String> {
    turns
        .iter()
        .flat_map(|turn| {
            turn.parts.iter().filter_map(|part| match part {
                ReferencePart::Text { text, .. } | ReferencePart::Thinking { text, .. } => Some(text.clone()),
                _ => None,
            })
        })
        .filter(|text| !text.trim().is_empty())
        .collect()
}

pub(crate) mod lane_launch;
mod paired_lane;
pub(crate) mod panel_autonomy;

#[cfg(all(test, unix))]
#[path = "hub_runtime/replay_bridge_tests.rs"]
mod replay_bridge_tests;

struct DaemonBridge {
    client: DaemonClient,
    /// The in-process gateway, when the bridge runs inside the daemon. A confirmed send needs
    /// it to watch the observer log; without it a send counts as started once accepted.
    gateway: Option<Arc<crate::remote::RemoteGatewayState>>,
    /// The hub generation whose supervisor dispatches this bridge delivers
    /// ([`DaemonBridge::for_generation`]); `None` outside one.
    generation: Option<BridgeGeneration>,
}

/// What a generation's bridge checks before it sends a supervisor dispatch: the generation's
/// typing-fence revocations (a local pane) and the hub store the claim is re-read from right
/// before a paired host is sent to.
#[derive(Clone)]
struct BridgeGeneration {
    revocations: Arc<ferryx_hub::supervisor::delivery::Revocations>,
    pool: ferryx_hub::goals::SqlitePool,
}

impl DaemonBridge {
    /// A bridge outside any hub generation.
    fn new(client: DaemonClient, gateway: Option<Arc<crate::remote::RemoteGatewayState>>) -> Self {
        Self { client, gateway, generation: None }
    }

    /// This bridge for the hub generation whose supervisor state is `runtime` over `pool`.
    fn for_generation(
        &self,
        runtime: &ferryx_hub::supervisor::SupervisorRuntime,
        pool: ferryx_hub::goals::SqlitePool,
    ) -> Self {
        Self {
            client: self.client.clone(),
            gateway: self.gateway.clone(),
            generation: Some(BridgeGeneration {
                revocations: Arc::clone(runtime.revocations()),
                pool,
            }),
        }
    }
}

impl DaemonBridge {
    /// The daemon workspace a pane in `cwd` launches into: the `FERRYX_HUB_WORKSPACE` override
    /// when set, else a machine workspace registered for `cwd`'s own git top level, so a lane's
    /// linked worktree is its own root and passes the daemon root jail.
    async fn lane_workspace(&self, cwd: &str) -> Result<String, HubError> {
        let configured = ferryx_hub::hub_env::var("FERRYX_HUB_WORKSPACE").ok();
        self.lane_workspace_with(configured, cwd).await
    }

    async fn lane_workspace_with(
        &self,
        configured: Option<String>,
        cwd: &str,
    ) -> Result<String, HubError> {
        if let Some(workspace) = configured.filter(|value| !value.trim().is_empty()) {
            return Ok(workspace);
        }
        let Some(services) = self
            .gateway
            .as_ref()
            .and_then(|gateway| gateway.machine_services.as_ref())
        else {
            return Err(HubError::config(
                "FERRYX_HUB_WORKSPACE is unset and this hub runs outside the daemon, so it has no machine workspace to launch a pane in",
            ));
        };
        let workspaces = Arc::clone(&services.workspaces);
        let root = cwd.to_owned();
        crate::ipc::run_blocking(move || {
            workspaces
                .register_machine(&root)
                .map_err(crate::ipc::error::IpcError::internal)
        })
        .await
        .map_err(|error| {
            HubError::message(format!("could not register a workspace for lane {cwd}: {error}"))
        })
    }
}

fn hub_send_outcome(outcome: crate::agent_control::delivery::SendOutcome) -> ferryx_hub::goals::SendOutcome {
    use crate::agent_control::delivery::SendOutcome as Daemon;
    use ferryx_hub::goals::SendOutcome as Hub;
    match outcome {
        Daemon::Started => Hub::Started,
        Daemon::Uncertain { code } => Hub::Uncertain { code },
        Daemon::Refused { code } => Hub::Refused { code },
    }
}

#[async_trait]
impl AgentControl for DaemonBridge {
    async fn execute(&self, host_id: Option<&str>, op: AgentOp) -> Result<Value, HubError> {
        let request = to_agent_control_op(&op).map_err(HubError::message)?;
        let host_id = host_id
            .filter(|host| *host != ferryx_hub::agent_control::LOCAL_HOST_ID && !host.is_empty())
            .map(str::to_owned);
        // A supervisor input carries this machine's lease fence, asked right before the send;
        // a machine that is not the lease holder now sends nothing.
        let (supervisor_fence, supervisor_account) = crate::agent_control::fence::wire(
            crate::agent_control::fence::stamp_for(&request).map_err(|refusal| {
                HubError::message(format!("{} {}", refusal.code(), refusal.message()))
            })?,
        );
        let response = self
            .client
            .send_request(DaemonRequest::AgentControl {
                request,
                host_id,
                supervisor_fence,
                supervisor_account,
            })
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        match response {
            DaemonResponse::AgentControlOk { result } => Ok(result),
            DaemonResponse::Error { message, code, .. } => {
                Err(HubError::message(format!("{} {message}", code.unwrap_or_default())))
            }
            _ => Err(HubError::message("the daemon returned an unexpected agent-control response")),
        }
    }

    async fn send_confirmed(
        &self,
        host_id: Option<&str>,
        session_id: &str,
        text: &str,
        request_id: &str,
    ) -> ferryx_hub::goals::SendOutcome {
        let local = host_id
            .is_none_or(|host| host.is_empty() || host == ferryx_hub::agent_control::LOCAL_HOST_ID);
        // A local send is confirmed only by the in-process observer. Without one (the
        // standalone `ferryx-cli mcp` process) a raw send could never be confirmed, so it is
        // not attempted and never reported as started.
        if local && self.gateway.is_none() {
            return ferryx_hub::goals::SendOutcome::Refused {
                code: ferryx_hub::goals::loop_driver::OBSERVER_UNAVAILABLE.into(),
            };
        }
        let Some(gateway) = self.gateway.as_ref().filter(|_| local) else {
            // A paired host's send counts as started only from that host's own start receipt
            // naming this request and session; its acceptance alone never does.
            let send = ferryx_hub::agent_control::WorkerSend {
                host_id: host_id.map(str::to_owned),
                session_id: session_id.to_owned(),
                text: text.to_owned(),
                request_id: request_id.to_owned(),
            };
            return self.deliver(&send).await.send_outcome(&send);
        };
        if let Err(refusal) = crate::agent_control::fence::admit_stamped(gateway).await {
            return ferryx_hub::goals::SendOutcome::Refused {
                code: refusal.code().to_owned(),
            };
        }
        hub_send_outcome(
            crate::agent_control::delivery::send_confirmed(
                gateway,
                session_id,
                text.to_owned(),
                request_id.to_owned(),
                crate::agent_control::delivery::turn_start_deadline(),
            )
            .await,
        )
    }

    /// One supervisor dispatch with a causal start receipt. On this machine the in-process
    /// observer attributes the start (`agent_control::delivery::deliver`); a paired host runs
    /// the same delivery and answers with its own receipt, and a host without
    /// `agentControlReceiptsV1` is never sent it. Without an observer nothing is sent.
    async fn deliver(
        &self,
        send: &ferryx_hub::agent_control::WorkerSend,
    ) -> ferryx_hub::agent_control::Delivery {
        let delivery = self.deliver_once(send).await;
        log_refusal(send, &delivery);
        delivery
    }
}

/// The delivery boundary's record of a refusal: the code and the target's own words, which
/// the hub's hold detail alone never kept.
fn log_refusal(
    send: &ferryx_hub::agent_control::WorkerSend,
    delivery: &ferryx_hub::agent_control::Delivery,
) {
    if let ferryx_hub::agent_control::Delivery::Refused { code } = delivery {
        tracing::warn!(
            request_id = %send.request_id,
            session_id = %send.session_id,
            host = send.host_id.as_deref().unwrap_or(ferryx_hub::agent_control::LOCAL_HOST_ID),
            code = %code,
            message = code.message().unwrap_or("(the target gave no reason)"),
            "a supervisor delivery was refused before anything was typed"
        );
    }
}

impl DaemonBridge {
    /// [`AgentControl::deliver`] without its refusal log.
    async fn deliver_once(
        &self,
        send: &ferryx_hub::agent_control::WorkerSend,
    ) -> ferryx_hub::agent_control::Delivery {
        use ferryx_hub::agent_control::Delivery;
        let deadline = crate::agent_control::delivery::turn_start_deadline();
        let op = AgentControlOp::Deliver {
            session_id: send.session_id.clone(),
            text: send.text.clone(),
            request_id: send.request_id.clone(),
            observe_ms: u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
        };
        let remote = send
            .host_id
            .as_deref()
            .filter(|host| !host.is_empty() && *host != ferryx_hub::agent_control::LOCAL_HOST_ID);
        let Some(host_id) = remote else {
            let Some(gateway) = self.gateway.as_ref() else {
                return Delivery::Unsupported {
                    code: ferryx_hub::goals::loop_driver::OBSERVER_UNAVAILABLE.into(),
                };
            };
            // The supervisor's owner fence is asked inside the pane's input step, right before
            // the first byte: a pause, cancel or correction that landed while the delivery
            // waited for the pane refuses it with a code that proves nothing was typed. It is
            // one-shot: once the first byte is allowed, the ask before Enter always passes.
            // The lease fence is ratcheted on this machine's daemon before that.
            if let Err(refusal) = crate::agent_control::fence::admit_stamped(gateway).await {
                return Delivery::from_error(Some(refusal.code()), Some(refusal.message().as_str()));
            }
            let revocations = self.generation.as_ref().map_or_else(
                || Arc::new(ferryx_hub::supervisor::delivery::Revocations::default()),
                |generation| Arc::clone(&generation.revocations),
            );
            let fence = crate::agent_control::delivery::supervisor_fence(&revocations, &send.request_id);
            return match crate::remote::server::agent_control_service::handle_as(
                gateway,
                op,
                "owner",
                Some(fence),
            )
            .await
            {
                Ok(result) => crate::agent_control::delivery::hub_delivery_from_reply(&result),
                Err(error) => crate::agent_control::delivery::hub_delivery(Err(error)),
            };
        };
        let (supervisor_fence, supervisor_account) =
            match crate::agent_control::fence::stamp_for(&op) {
                Ok(fence) => crate::agent_control::fence::wire(fence),
                Err(refusal) => {
                    return Delivery::from_error(Some(refusal.code()), Some(refusal.message().as_str()))
                }
            };
        let request = DaemonRequest::AgentControl {
            request: op,
            host_id: Some(host_id.to_owned()),
            supervisor_fence,
            supervisor_account,
        };
        if let Some(refused) = self.paired_claim_moved(&send.request_id).await {
            return refused;
        }
        match self.client.send_request(request).await {
            Ok(DaemonResponse::AgentControlOk { result }) => {
                crate::agent_control::delivery::hub_delivery_from_reply(&result)
            }
            Ok(DaemonResponse::Error { code, message, .. }) => {
                Delivery::from_error(code.as_deref(), Some(message.as_str()))
            }
            // Whether the daemon forwarded the request cannot be known.
            Ok(_) | Err(_) => Delivery::Uncertain {
                accepted: false,
                code: ferryx_hub::agent_control::SEND_FAILED.into(),
            },
        }
    }
}

impl DaemonBridge {
    /// A paired host has no typing fence of this hub's, so the claim is re-read from the store
    /// right before the wire send, never after: an owner hold, correction or generation change
    /// committed after the dispatcher confirmed the claim (here or by `ferryx-cli mcp`) sends
    /// nothing. A moved claim is also revoked in the generation's fence, so the dispatcher
    /// reads the refusal as a revocation and releases the claim; an unreadable one is refused
    /// as a plain pre-write refusal. `None` when the send may go (or the bridge serves no
    /// generation, which sends no supervisor dispatch).
    async fn paired_claim_moved(&self, request_id: &str) -> Option<ferryx_hub::agent_control::Delivery> {
        let generation = self.generation.as_ref()?;
        let error = match ferryx_hub::supervisor::claim_still_current(&generation.pool, request_id).await {
            Ok(()) => return None,
            // Not a supervisor dispatch (a lane oversight reminder, an owner send): nothing to
            // re-check, it goes as it always did.
            Err(ferryx_hub::supervisor::SupervisorError::NotFound { kind: "dispatch", .. }) => return None,
            Err(error) => error,
        };
        if matches!(error, ferryx_hub::supervisor::SupervisorError::NotClaimable { .. }) {
            generation.revocations.revoke([request_id]);
        }
        tracing::info!(request_id, %error, "a paired send was refused: its claim is no longer current");
        Some(ferryx_hub::agent_control::Delivery::Refused {
            code: ferryx_hub::agent_control::RefusalCode::new(ferryx_hub::supervisor::dispatcher::BUSY_PANE_REFUSAL)
                .with_message(Some(&format!("{}: {error}", ferryx_hub::supervisor::delivery::SEND_REVOKED))),
        })
    }
}

impl DaemonBridge {
    /// [`lane_launch::settle_new_pane`] against the in-process gateway. Nothing to settle
    /// (no hub-created worktree for claude, no pinned model) needs no gateway; anything else
    /// does, and a hub outside the daemon holds the pane instead.
    async fn settle_lane_pane(
        &self,
        agent: &str,
        session_id: &str,
        cwd: &str,
        lane: &ferryx_hub::agent_control::LaneLaunch,
    ) -> Result<(), String> {
        let trust_step =
            lane_launch::trust_dialog(agent).is_some() && lane.owned_worktree.is_some();
        if !trust_step && lane.model.is_none() {
            return Ok(());
        }
        let Some(gateway) = self.gateway.as_ref() else {
            return Err("this hub runs outside the daemon, so it cannot watch the new lane pane".to_owned());
        };
        let agent_trusts = match (&lane.owned_worktree, trust_step) {
            (Some(tree), true) => lane_launch::agent_trusts_repo(agent, &tree.repo).await,
            _ => false,
        };
        let pane = lane_launch::GatewayPane {
            state: Arc::clone(gateway),
        };
        lane_launch::settle_new_pane(&pane, agent, session_id, cwd, lane, agent_trusts).await
    }
}

/// A git remote URL in a form two checkouts of one repository share.
pub(crate) fn remote_key(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    url.strip_suffix(".git").unwrap_or(url).to_ascii_lowercase()
}

impl DaemonBridge {
    async fn paired(
        &self,
        host: &crate::paired_host::inventory::HostView,
        operation: crate::paired_host::client::Operation,
    ) -> Result<crate::paired_host::client::OperationResult, HubError> {
        let request = crate::paired_host::client::OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation,
        };
        self.client
            .paired_host_operation(request)
            .await
            .map(|response| response.result)
            .map_err(|error| HubError::message(format!("{} paired host {}", error.code, host.host_id)))
    }
}

/// The coding agents a supervisor lane may start, when the owner has not configured one, in
/// preference order. These are registry ids, not command names: the engine's own agent CLI is
/// `maho` (its command is `mhc`). A hub install has the engine far more often than a
/// third-party CLI; `claude` is what the todo 12 journey used by hand.
pub const LANE_AGENT_ORDER: &[&str] = &["claude", "codex", "maho", "opencode", "omo"];

/// The agent a supervisor lane starts: the owner's configured one when it is installed, else
/// the first of [`LANE_AGENT_ORDER`] that is. `None` when no candidate is installed, so the
/// caller holds the goal instead of opening a shell for it.
pub(crate) fn lane_agent(
    configured: Option<&str>,
    installed: impl Fn(&str) -> bool,
) -> Option<&'static crate::agent_detect::registry::AgentSpec> {
    use crate::agent_detect::registry::{self, AgentSpec};
    let runnable = |spec: &AgentSpec| {
        spec.command_names
            .first()
            .is_some_and(|command| installed(command))
    };
    // A configured agent that is not installed is not silently replaced: the launch would
    // otherwise run a worker under an agent the owner did not choose.
    if let Some(id) = configured.map(str::trim).filter(|id| !id.is_empty()) {
        return registry::by_id(id).filter(|spec| runnable(spec));
    }
    LANE_AGENT_ORDER
        .iter()
        .find_map(|id| registry::by_id(id).filter(|spec| runnable(spec)))
}

#[async_trait]
impl TaskLauncher for DaemonBridge {
    /// Opens the lane pane through the owner's own agent launch (`ferryx-cli agents spawn`), so
    /// the pane's foreground process is a coding agent, never a shell: a supervisor types its
    /// worker instruction into this pane, and a shell would only reject it.
    ///
    /// The agent is the owner's configured one (`FERRYX_HUB_LANE_AGENT`) when it is installed,
    /// else the first installed agent of [`LANE_AGENT_ORDER`]. Nothing installed means nothing
    /// launched: the goal is held instead of being typed into a shell.
    async fn launch_agent_pane(
        &self,
        cwd: &str,
    ) -> Result<ferryx_hub::agent_control::LaunchedAgent, HubError> {
        self.launch_lane_agent_pane(cwd, &ferryx_hub::agent_control::LaneLaunch::default())
            .await
    }

    /// [`TaskLauncher::launch_agent_pane`] with the lane's context: a pinned lane model starts
    /// the agent with its model flag (an agent without one is not started), and once the pane
    /// exists it must pass [`lane_launch::settle_new_pane`] (the trust handshake for a
    /// hub-created worktree, the model readback). A pane that does not is returned with its
    /// hold reason, so the dispatcher binds it and sends nothing.
    async fn launch_lane_agent_pane(
        &self,
        cwd: &str,
        lane: &ferryx_hub::agent_control::LaneLaunch,
    ) -> Result<ferryx_hub::agent_control::LaunchedAgent, HubError> {
        use ferryx_hub::agent_control::{AGENT_LAUNCH_UNAVAILABLE, LANE_MODEL_UNVERIFIED};
        let workspace = self.lane_workspace(cwd).await?;
        let preferred = ferryx_hub::hub_env::var("FERRYX_HUB_LANE_AGENT").ok();
        let Some(agent) = lane_agent(preferred.as_deref(), |command| {
            crate::ipc::agents::resolve_binary(
                command,
                &crate::terminal::shell::legacy_search_paths(),
            )
            .is_some()
        }) else {
            return Err(HubError::message(format!(
                "{AGENT_LAUNCH_UNAVAILABLE}: no coding agent of {} is installed on this machine, so lane {cwd} has no agent to run",
                LANE_AGENT_ORDER.join(", ")
            )));
        };
        let args = match &lane.model {
            None => Vec::new(),
            Some(model) => ferryx_hub::supervisor::lane_launch::model_args(agent.id, model)
                .ok_or_else(|| {
                    HubError::message(format!(
                        "{LANE_MODEL_UNVERIFIED}: {} cannot be started on the pinned lane model {model}",
                        agent.id
                    ))
                })?,
        };
        // The request shape `ferryx-cli agents spawn --agent <name> --cwd <dir>` sends, with no
        // prompt: the supervisor's instruction is delivered afterwards under its own request id,
        // so the turn it starts is attributed to that dispatch.
        let request = AgentControlOp::Spawn {
            agent: agent.id.to_owned(),
            cwd: cwd.to_owned(),
            workspace_id: Some(workspace),
            parent_session_id: None,
            name: None,
            prompt: None,
            command: None,
            args,
            request_id: hub_spawn_request_id(),
        };
        let (supervisor_fence, supervisor_account) = crate::agent_control::fence::wire(
            crate::agent_control::fence::stamp_for(&request).map_err(|refusal| {
                HubError::message(format!("{} {}", refusal.code(), refusal.message()))
            })?,
        );
        let response = self
            .client
            .send_request(DaemonRequest::AgentControl {
                request,
                host_id: None,
                supervisor_fence,
                supervisor_account,
            })
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        match response {
            DaemonResponse::AgentControlOk { result } => {
                let session_id = result
                    .get("session")
                    .and_then(|session| session.get("sessionId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| HubError::message("the daemon's agent spawn named no session"))?
                    .to_owned();
                let hold = self.settle_lane_pane(agent.id, &session_id, cwd, lane).await.err();
                Ok(ferryx_hub::agent_control::LaunchedAgent {
                    agent: agent.id.to_owned(),
                    session_id,
                    hold,
                })
            }
            DaemonResponse::Error { message, code, .. } => Err(HubError::message(match code {
                Some(code) => format!("{code} {message}"),
                None => message,
            })),
            _ => Err(HubError::message(
                "the daemon returned an unexpected answer to the lane's agent spawn",
            )),
        }
    }

    async fn remote_hosts(&self) -> Result<Vec<String>, HubError> {
        use crate::paired_host::inventory::{AuthStatus, GrantScope};
        let hosts = self
            .client
            .paired_host_list()
            .await
            .map_err(|error| HubError::message(error.message))?;
        Ok(hosts
            .into_iter()
            .filter(|host| {
                host.grant_scope == GrantScope::Machine
                    && host.auth_status == AuthStatus::Paired
                    && host.online
                    && host.unavailable_reason.is_none()
            })
            .map(|host| host.host_id)
            .collect())
    }

    async fn launch_remote_pane(
        &self,
        host_id: &str,
        cwd: &str,
        lane_key: &str,
    ) -> Result<ferryx_hub::agent_control::RemotePane, HubError> {
        use crate::paired_host::client::{Operation, OperationResult};
        use crate::remote::machine_protocol as m;
        let output = ferryx_hub::child_env::command("git")
            .arg("-C")
            .arg(cwd)
            .args(["config", "--get", "remote.origin.url"])
            .output()
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        let origin = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !output.status.success() || origin.is_empty() {
            return Err(HubError::message(format!("{cwd} has no origin remote to match on a paired host")));
        }
        let host = self
            .client
            .paired_host_list()
            .await
            .map_err(|error| HubError::message(error.message))?
            .into_iter()
            .find(|host| host.host_id == host_id)
            .ok_or_else(|| HubError::message(format!("no paired host is named {host_id}")))?;
        let OperationResult::Projects(projects) = self.paired(&host, Operation::Projects).await? else {
            return Err(HubError::message("the paired host answered projects with another result"));
        };
        let wanted = remote_key(&origin);
        let workspace_id = projects
            .projects
            .iter()
            .find(|project| {
                project.metadata.availability == m::Availability::Ready
                    && project.metadata.git_remote.as_deref().is_some_and(|url| remote_key(url) == wanted)
            })
            .map(|project| project.remote_workspace_id.clone())
            .ok_or_else(|| HubError::message(format!("{host_id} has no ready project for {origin}")))?;
        let worktree = m::WorktreeIdentity { ws_id: workspace_id.clone(), slug: format!("lane-{lane_key}") };
        let created = self
            .paired(
                &host,
                Operation::CreateWorktree {
                    request: m::CreateWorktreeRequest {
                        request_id: uuid::Uuid::new_v4().to_string(),
                        workspace_id: workspace_id.clone(),
                        worktree: worktree.clone(),
                        base_ref: None,
                    },
                },
            )
            .await;
        // A lane relaunched after a failed start reuses the worktree it already has.
        if let Err(error) = created {
            if !error.to_string().starts_with("WORKTREE_EXISTS") {
                return Err(error);
            }
        }
        let OperationResult::CreateSession(session) = self
            .paired(
                &host,
                Operation::CreateSession {
                    request: m::CreateSessionRequest {
                        request_id: uuid::Uuid::new_v4().to_string(),
                        workspace_id,
                        worktree: Some(worktree),
                        worktree_path: None,
                        cols: 100,
                        rows: 32,
                        inherit_from_session_id: None,
                        cwd_relative: None,
                        startup: m::Startup::Shell,
                    },
                },
            )
            .await?
        else {
            return Err(HubError::message("the paired host answered create session with another result"));
        };
        Ok(ferryx_hub::agent_control::RemotePane { session_id: session.target.session_id, cwd: session.cwd })
    }

    async fn launch_pane(&self, cwd: &str, command: &[String]) -> Result<String, HubError> {
        let workspace = self.lane_workspace(cwd).await?;
        let shell = if command.is_empty() {
            None
        } else {
            Some(command.join(" "))
        };
        self.client
            .spawn_terminal(
                hub_spawn_request_id(),
                workspace,
                crate::daemon::session_service::SpawnOptions {
                    worktree: None,
                    cwd: Some(cwd.to_owned()),
                    cols: 100,
                    rows: 32,
                    shell,
                },
            )
            .await
            .map_err(|error| HubError::message(error.to_string()))
    }
}

/// A fresh daemon spawn request id for each pane the hub launches. The daemon treats a reused
/// id as a retry of the same spawn (session_service `handle_spawn`): with the same options it
/// returns the live pane it already made, with other options it refuses. One id per process
/// therefore gave a second supervisor goal the first goal's pane, or refused its launch.
fn hub_spawn_request_id() -> String {
    format!(
        "hub-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    )
}

/// `ferryx hub migrate [--from-omo <db>] [--dry-run]` copies live gateway state.
/// `ferryx hub stop` and `ferryx hub start` talk to the hub control socket.
/// They do not restart the daemon, so live PTY sessions stay up.
/// The report is row counts only.
pub fn run_hub_cli(args: &[String]) -> i32 {
    let mut source = None;
    let mut cwd = None;
    let mut record_as = None;
    let mut dry = false;
    let mut rest = args.iter().skip(2);
    match rest.next().map(String::as_str) {
        Some("stop") => return hub_control(ferryx_hub::control::ControlOp::Stop, false),
        Some("start") => return hub_control(ferryx_hub::control::ControlOp::Start, false),
        Some("status") => {
            return match rest.next().map(String::as_str) {
                None => hub_control(ferryx_hub::control::ControlOp::Status, false),
                Some("--check") => hub_control(ferryx_hub::control::ControlOp::Status, true),
                Some(other) => {
                    eprintln!("unknown argument {other}");
                    2
                }
            };
        }
        Some("env") => return hub_env_cli(&args[3.min(args.len())..]),
        Some("telegram") => return hub_telegram_cli(&args[3.min(args.len())..]),
        Some("setup") => return setup::hub_setup_cli(&args[3.min(args.len())..]),
        Some("cron") => return hub_cron_cli(&args[3.min(args.len())..]),
        Some("lease") => return hub_lease_cli(&args[3.min(args.len())..]),
        Some("move-here") => return hub_move_here_cli(&args[3.min(args.len())..]),
        Some("adopt-archived") => return hub_adopt_archived_cli(&args[3.min(args.len())..]),
        Some("migrate") => {}
        _ => {
            eprintln!("usage: ferryx hub migrate [--from-omo <db>] [--cwd <dir>] [--imported-from <db>] [--dry-run]");
            eprintln!("       ferryx hub stop | start | status [--check]");
            eprintln!("       {HUB_TELEGRAM_USAGE}");
            eprintln!("       {}", setup::HUB_SETUP_USAGE);
            eprintln!(
                "       ferryx hub env import [--from-plist <omo plist>] | ferryx hub env keys"
            );
            eprintln!("       ferryx hub cron list | ferryx hub cron model <job-id> <provider/model | --clear> | ferryx hub cron approve-rerun <problem-id> | ferryx hub cron run-now <job-id> [--json] [--started-by <caller>]");
            eprintln!("       ferryx hub lease reset-capability");
            eprintln!("       ferryx hub move-here [--force [--confirm]] [--replace-local]");
            eprintln!("       ferryx hub adopt-archived [--goal <id> | --all]");
            return 2;
        }
    }
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--dry-run" => dry = true,
            "--from-omo" => source = rest.next().map(std::path::PathBuf::from),
            "--cwd" => cwd = rest.next().map(std::path::PathBuf::from),
            "--imported-from" => record_as = rest.next().map(std::path::PathBuf::from),
            other if !other.starts_with('-') && source.is_none() => {
                source = Some(std::path::PathBuf::from(other));
            }
            other => {
                eprintln!("unknown argument {other}");
                return 2;
            }
        }
    }
    let source = match source {
        Some(path) => path,
        None => {
            let home = std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default();
            match ferryx_hub::import::discover_omo_database(&home) {
                Some(path) => path,
                None => {
                    eprintln!("omo database not found. Pass --from-omo PATH.");
                    eprintln!("Looked at the gateway plist WorkingDirectory, ~/code/project/omon-gateway/omon_gateway.db, then ~/.omon/gateway.db.");
                    return 1;
                }
            }
        }
    };
    println!("source {}", source.display());
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let config = match HubConfig::load() {
            Ok(config) => config,
            Err(error) => {
                eprintln!("config: {error}");
                return 1;
            }
        };
        let path = config.database_path.clone().unwrap_or_else(ferryx_hub::hub::default_database_path);
        match ferryx_hub::import::open_and_migrate(&path, &source, dry, cwd.as_deref(), record_as.as_deref()).await {
            Ok(report) => {
                println!("dry_run {dry}");
                println!("cron_jobs {}", report.cron_jobs);
                println!("inbox_items {}", report.inbox_items);
                println!("proposals {}", report.proposals);
                println!("allowlist {}", report.allowlist);
                println!("bot_profiles {}", report.bot_profiles);
                println!("lanes {}", report.lanes);
                println!("lane_threads {}", report.lane_threads);
                println!("cron_jobs_enabled {}", report.cron_jobs_enabled);
                if let Some(channel) = report.slack_home_channel.as_deref() {
                    println!("slack_home_channel {channel}");
                }
                for (name, count) in &report.tables {
                    println!("table {name} {count}");
                }
                let plist = omo_plist_path();
                if !dry && plist.exists() {
                    match import_omo_env(&plist) {
                        Ok(keys) => println!("env_keys_imported {}", keys.len()),
                        Err(error) => eprintln!("omo env was not imported: {error}"),
                    }
                }
                0
            }
            Err(error) => {
                eprintln!("migrate: {error}");
                1
            }
        }
    })
}

/// `ferryx hub cron list` prints each job with the model it runs on; `ferryx hub cron model
/// <id> <provider/model>` pins one job to a model and `--clear` returns it to the background
/// model. Edits go to the hub database directly, so the daemon does not need a restart: the
/// scheduler reads the payload at every run. `ferryx hub cron approve-rerun <problem-id>`
/// approves one more verified rerun of a cron problem waiting on the owner, over the owner-only
/// hub control socket. `ferryx hub cron run-now <job-id> [--json] [--started-by <caller>]` runs
/// one job now and waits for its receipt ([`hub_cron_run_now`]).
fn hub_cron_cli(args: &[String]) -> i32 {
    const USAGE: &str =
        "usage: ferryx hub cron list | ferryx hub cron model <job-id> <provider/model | --clear> | ferryx hub cron approve-rerun <problem-id> | ferryx hub cron run-now <job-id> [--json] [--started-by <caller>]";
    if args.first().map(String::as_str) == Some("run-now") {
        return match RunNow::parse(&args[1..]) {
            Some(request) => hub_cron_run_now(&request),
            None => {
                eprintln!("{USAGE}");
                2
            }
        };
    }
    enum Op {
        List,
        Model(String, Option<String>),
    }
    let op = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["list"] => Op::List,
        ["approve-rerun", id] => {
            return match id.parse::<i64>() {
                Ok(problem) => hub_control(ferryx_hub::control::ControlOp::ApproveRerun(problem), false),
                Err(_) => {
                    eprintln!("{USAGE}");
                    2
                }
            };
        }
        ["model", id, "--clear"] => Op::Model((*id).to_owned(), None),
        ["model", id, model] if !model.starts_with('-') => {
            Op::Model((*id).to_owned(), Some((*model).to_owned()))
        }
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let config = HubConfig::load().unwrap_or_default();
        let path = config.database_path.clone().unwrap_or_else(ferryx_hub::hub::default_database_path);
        if !path.exists() {
            eprintln!("hub database not found at {}", path.display());
            return 1;
        }
        let pool = match ferryx_hub::storage::connect(&path).await {
            Ok(pool) => pool,
            Err(error) => {
                eprintln!("hub database: {error}");
                return 1;
            }
        };
        match op {
            Op::List => {
                let jobs = match ferryx_hub::cron_exec::job_models(&pool).await {
                    Ok(jobs) => jobs,
                    Err(error) => {
                        eprintln!("cron list: {error}");
                        return 1;
                    }
                };
                for job in jobs {
                    let state = if job.enabled { "enabled" } else { "disabled" };
                    let source = if job.overridden { "job" } else { "default" };
                    println!("{}\t{state}\t{}\t{source}", job.id, job.model);
                }
                0
            }
            Op::Model(id, model) => {
                match ferryx_hub::cron_exec::set_model_override(&pool, &id, model.as_deref()).await {
                    Ok(Some(now)) => {
                        println!("{id} {now}");
                        0
                    }
                    Ok(None) => {
                        eprintln!("cron job {id} not found");
                        1
                    }
                    Err(error) => {
                        eprintln!("cron model: {error}");
                        2
                    }
                }
            }
        }
    })
}

/// One `ferryx hub cron run-now` request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunNow {
    job: String,
    json: bool,
    /// Recorded on the run's `cron_runs.started_by`: `run-now` unless the caller names itself
    /// (a cron goal's verifier passes `verifier:<goal_id>`).
    started_by: String,
}

impl RunNow {
    fn parse(args: &[String]) -> Option<Self> {
        let mut job = None;
        let mut json = false;
        let mut started_by = None;
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--json" => json = true,
                "--started-by" => {
                    let caller = rest.next()?;
                    if caller.trim().is_empty() || caller.trim() != caller || started_by.is_some() {
                        return None;
                    }
                    started_by = Some(caller.clone());
                }
                other if !other.starts_with('-') && job.is_none() && !other.is_empty() => {
                    job = Some(other.to_owned());
                }
                _ => return None,
            }
        }
        Some(Self {
            job: job?,
            json,
            started_by: started_by
                .unwrap_or_else(|| ferryx_hub::schedule::STARTED_BY_RUN_NOW.to_owned()),
        })
    }

    /// The `cron-run-now.sock` line: `{"id":"<job>","startedBy":"<caller>"}`.
    fn line(&self) -> String {
        format!(
            "{}\n",
            json!({ "id": self.job, "startedBy": self.started_by })
        )
    }
}

/// Longest wait for a run-now receipt. A cron goal's verifier is itself bounded at 120 s.
#[cfg(unix)]
const RUN_NOW_RECEIPT_WAIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Prints the outcome of one run-now receipt line and returns the exit code: 0 only when the
/// run succeeded (and delivered, when it delivers), 1 otherwise. `--json` prints
/// `{"runId", "status"}` (plus `error` when there is one).
fn report_run_now(request: &RunNow, receipt: &str) -> i32 {
    let receipt: Value = match serde_json::from_str(receipt.trim()) {
        Ok(receipt) => receipt,
        Err(error) => {
            eprintln!("cron run-now: unreadable receipt: {error}");
            return 1;
        }
    };
    let status = receipt["status"].as_str().unwrap_or("failed");
    let error = receipt["error"]
        .as_str()
        .or_else(|| receipt["last_delivery_error"].as_str());
    let succeeded = status == "succeeded" && receipt["last_delivery_error"].is_null();
    let run_id = receipt["run_id"].as_str().unwrap_or("");
    if request.json {
        let mut out = json!({ "runId": run_id, "status": status });
        if let Some(error) = error {
            out["error"] = json!(error);
        }
        println!("{out}");
    } else {
        println!("{} {run_id} {status}", request.job);
        if let Some(error) = error {
            eprintln!("{error}");
        }
    }
    i32::from(!succeeded)
}

/// `ferryx hub cron run-now`: on unix over the hub's `cron-run-now.sock`, so the run happens in
/// the hub that owns the schedule; elsewhere (no socket) in this process on the hub database.
fn hub_cron_run_now(request: &RunNow) -> i32 {
    #[cfg(unix)]
    let receipt = {
        let (_, socket) = ferryx_hub::schedule::socket_paths(&home_dir());
        run_now_over_socket(&socket, request)
    };
    #[cfg(not(unix))]
    let receipt = {
        let config = HubConfig::load().unwrap_or_default();
        let path = config
            .database_path
            .clone()
            .unwrap_or_else(ferryx_hub::hub::default_database_path);
        run_now_in_process(&path, request)
    };
    match receipt {
        Ok(receipt) => report_run_now(request, &receipt),
        Err(error) => {
            eprintln!("cron run-now: {error}");
            1
        }
    }
}

/// Sends `request` to the run-now socket at `socket` and reads the one receipt line the hub
/// writes once the run finished.
#[cfg(unix)]
fn run_now_over_socket(socket: &std::path::Path, request: &RunNow) -> Result<String, String> {
    use std::io::{BufRead, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|error| format!("the hub is not reachable at {}: {error}", socket.display()))?;
    stream
        .set_read_timeout(Some(RUN_NOW_RECEIPT_WAIT))
        .map_err(|error| error.to_string())?;
    stream
        .write_all(request.line().as_bytes())
        .map_err(|error| error.to_string())?;
    let mut line = String::new();
    std::io::BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|error| format!("no receipt: {error}"))?;
    if line.trim().is_empty() {
        return Err("the hub closed the socket without a receipt".into());
    }
    Ok(line)
}

/// Runs the job in this process on the hub database at `database` (targets without the unix
/// socket), recording `started_by` like the socket does, and returns the receipt line.
#[cfg_attr(unix, allow(dead_code))]
fn run_now_in_process(database: &std::path::Path, request: &RunNow) -> Result<String, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let receipt = runtime
        .block_on(ferryx_hub::schedule::run_now_in_process(
            database,
            &request.job,
            &request.started_by,
        ))
        .map_err(|error| error.to_string())?;
    serde_json::to_string(&receipt).map_err(|error| error.to_string())
}

fn omo_plist_path() -> std::path::PathBuf {
    home_dir().join("Library/LaunchAgents/ai.omon.gateway.plist")
}

/// Imports omo's launchd `EnvironmentVariables` into the hub env file so the hub does not
/// depend on the daemon's launchd environment. Prints key names only, never values.
///
/// `DISCORD_*` keys are skipped (their names go to stderr): Discord stays off unless
/// `FERRYX_HUB_DISCORD=1` is set by hand. Telegram keys are skipped the same way: Telegram runs
/// only after the owner stores a token with `ferryx hub telegram set-token`.
fn import_omo_env(plist: &std::path::Path) -> Result<Vec<String>, String> {
    let dest = ferryx_hub::hub_env::env_file_path().ok_or("HOME is not set")?;
    let mut incoming =
        ferryx_hub::hub_env::plist_environment(plist).map_err(|error| error.to_string())?;
    for key in ferryx_hub::hub_env::drop_discord_keys(&mut incoming) {
        eprintln!("skipped {key} (Discord is enabled only by FERRYX_HUB_DISCORD=1)");
    }
    for key in ferryx_hub::hub_env::drop_telegram_keys(&mut incoming) {
        eprintln!("skipped {key} (Telegram is enabled only by ferryx hub telegram set-token and set-owner)");
    }
    ferryx_hub::hub_env::write_merged(&dest, &incoming).map_err(|error| error.to_string())?;
    Ok(incoming.keys().cloned().collect())
}

/// `ferryx hub lease reset-capability` forgets that this daemon's relay once served the
/// supervisor lease, for a deliberate downgrade to a relay without it. Without the reset such a
/// relay leaves the hub `RELAY_LEASE_UNSUPPORTED` (standby), never holder.
fn hub_lease_cli(args: &[String]) -> i32 {
    use crate::daemon::supervisor_lease_client::{lease_file_path, reset_capability_latch};
    match args.first().map(String::as_str) {
        Some("reset-capability") if args.len() == 1 => {
            let Some(path) = lease_file_path() else {
                eprintln!("cannot resolve the Ferryx data directory");
                return 1;
            };
            match reset_capability_latch(&path) {
                Ok(()) => {
                    println!("supervisor lease capability latch cleared ({})", path.display());
                    0
                }
                Err(error) => {
                    eprintln!("could not clear the lease capability latch: {error}");
                    1
                }
            }
        }
        _ => {
            eprintln!("usage: ferryx hub lease reset-capability");
            2
        }
    }
}

/// Parses `move-here` flags: `--force` alone is refused; it needs `--confirm` (the person
/// read what a forced takeover loses). `--replace-local` is the owner's explicit consent to
/// archive and replace a local supervisor with another identity. Returns
/// `(force, confirm, replace_local)`; `Err` is the usage exit.
fn move_here_flags(args: &[String]) -> Result<(bool, bool, bool), String> {
    let (mut force, mut confirm, mut replace_local) = (false, false, false);
    for arg in args {
        match arg.as_str() {
            "--force" => force = true,
            "--confirm" => confirm = true,
            "--replace-local" => replace_local = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if confirm && !force {
        return Err("--confirm only confirms --force".to_owned());
    }
    Ok((force, confirm, replace_local))
}

/// `ferryx hub move-here [--force [--confirm]] [--replace-local]`: moves the supervisor to
/// this machine. A forced takeover is only sent after `--confirm`; without it the daemon is
/// asked unforced and its `SUPERVISOR_FORCE_REQUIRED` warning (what will be lost) is printed.
/// A hub holding another supervisor refuses `SUPERVISOR_IDENTITY_MISMATCH` unless
/// `--replace-local` is given (that local supervisor is then archived first).
fn hub_move_here_cli(args: &[String]) -> i32 {
    let (force, confirm, replace_local) = match move_here_flags(args) {
        Ok(flags) => flags,
        Err(message) => {
            eprintln!("{message}");
            eprintln!("usage: ferryx hub move-here [--force [--confirm]] [--replace-local]");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    let request = DaemonRequest::SupervisorMoveHere { force: force && confirm, replace_local };
    match runtime.block_on(DaemonClient::new().send_request(request)) {
        Ok(DaemonResponse::SupervisorMoveHereOk { moved: true }) => {
            println!("the supervisor runs on this machine now");
            0
        }
        Ok(DaemonResponse::SupervisorMoveHereOk { moved: false }) => {
            println!("the supervisor already runs on this machine");
            0
        }
        Ok(DaemonResponse::Error { message, code, .. }) => {
            eprintln!("{}: {message}", code.as_deref().unwrap_or("ERROR"));
            if code.as_deref() == Some(crate::supervisor_checkpoint::SUPERVISOR_FORCE_REQUIRED) {
                eprintln!("run 'ferryx hub move-here --force --confirm' to take over anyway");
            }
            if code.as_deref() == Some(ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH) {
                eprintln!("this machine runs another supervisor; add --replace-local to archive and replace it");
            }
            1
        }
        Ok(other) => {
            eprintln!("unexpected daemon response: {other:?}");
            1
        }
        Err(error) => {
            eprintln!("daemon: {}", error.message);
            1
        }
    }
}

fn hub_env_cli(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("import") => {
            let mut plist = omo_plist_path();
            let mut rest = args.iter().skip(1);
            while let Some(arg) = rest.next() {
                match arg.as_str() {
                    "--from-plist" => match rest.next() {
                        Some(path) => plist = std::path::PathBuf::from(path),
                        None => {
                            eprintln!("--from-plist needs a path");
                            return 2;
                        }
                    },
                    other => {
                        eprintln!("unknown argument {other}");
                        return 2;
                    }
                }
            }
            match import_omo_env(&plist) {
                Ok(keys) => {
                    if let Some(dest) = ferryx_hub::hub_env::env_file_path() {
                        println!("env_file {}", dest.display());
                    }
                    println!("imported_keys {}", keys.len());
                    for key in keys {
                        println!("key {key}");
                    }
                    println!("the running hub reads the file at its next start (handover or hub restart)");
                    0
                }
                Err(error) => {
                    eprintln!("hub env import: {error}");
                    1
                }
            }
        }
        Some("keys") => {
            let Some(path) = ferryx_hub::hub_env::env_file_path() else {
                eprintln!("HOME is not set");
                return 1;
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    println!("env_file {}", path.display());
                    for key in ferryx_hub::hub_env::parse_env_file(&text).keys() {
                        println!("key {key}");
                    }
                    0
                }
                Err(error) => {
                    eprintln!("{}: {error}", path.display());
                    1
                }
            }
        }
        _ => {
            eprintln!(
                "usage: ferryx hub env import [--from-plist <omo plist>] | ferryx hub env keys"
            );
            2
        }
    }
}

const HUB_TELEGRAM_USAGE: &str = "ferryx hub telegram set-token (reads the bot token from stdin) | clear-token | set-owner <numeric user id> [--home]";

/// `ferryx hub telegram ...`: the owner's Telegram setup. The bot token goes to the hub secret
/// file (`~/.ferryx/hub/secrets/telegram-bot-token`, mode 0600), read from stdin so it never
/// reaches the argument list, shell history or a log; it is never printed back. The owner id
/// (and `--home`, which makes Telegram the home platform) go to the hub env file. Refused
/// inside a Ferryx pane: an agent never sets up the owner's chat.
fn hub_telegram_cli(args: &[String]) -> i32 {
    if std::env::var_os("FERRYX_SESSION_ID").is_some_and(|session| !session.is_empty()) {
        eprintln!("hub telegram setup is the owner's act and is refused inside a Ferryx pane (FERRYX_SESSION_ID is set)");
        return crate::agent_control::EXIT_REFUSED;
    }
    let Some(home) = ferryx_hub::config::secret_home() else {
        eprintln!("neither HOME nor USERPROFILE is set");
        return 1;
    };
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["set-token"] => {
            use std::io::{BufRead as _, IsTerminal as _};
            if std::io::stdin().is_terminal() {
                eprintln!("paste the bot token from @BotFather and press Enter (or pipe it in: ferryx hub telegram set-token < token-file)");
            }
            let mut line = String::new();
            if let Err(error) = std::io::stdin().lock().read_line(&mut line) {
                eprintln!("stdin: {error}");
                return 1;
            }
            match store_telegram_token(&line, &home) {
                Ok(path) => {
                    println!("stored the Telegram bot token in {}", path.display());
                    println!("{TELEGRAM_RESTART_NOTE}");
                    0
                }
                Err(message) => {
                    eprintln!("{message}");
                    2
                }
            }
        }
        ["clear-token"] => match ferryx_hub::config::remove_secret_at(ferryx_hub::chat::telegram::TOKEN_KEY, &home) {
            Ok(removed) => {
                println!("{}", if removed { "removed the Telegram bot token" } else { "no stored Telegram bot token" });
                if ferryx_hub::hub_env::var(ferryx_hub::chat::telegram::TOKEN_KEY).is_ok()
                    || ferryx_hub::hub_env::var(&format!("{}_FILE", ferryx_hub::chat::telegram::TOKEN_KEY)).is_ok()
                {
                    println!("{} is still set in the environment or the hub env file", ferryx_hub::chat::telegram::TOKEN_KEY);
                }
                println!("{TELEGRAM_RESTART_NOTE}");
                0
            }
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        ["set-owner", id, rest @ ..] if rest.is_empty() || rest == ["--home"] => {
            let entries = match telegram_owner_entries(id, rest == ["--home"]) {
                Ok(entries) => entries,
                Err(message) => {
                    eprintln!("{message}");
                    return 2;
                }
            };
            match ferryx_hub::hub_env::set_file_entries(&entries) {
                Ok(_) => {
                    for key in entries.keys() {
                        println!("set {key}");
                    }
                    println!("{TELEGRAM_RESTART_NOTE}");
                    0
                }
                Err(error) => {
                    eprintln!("hub env file: {error}");
                    1
                }
            }
        }
        _ => {
            eprintln!("usage: {HUB_TELEGRAM_USAGE}");
            2
        }
    }
}

const TELEGRAM_RESTART_NOTE: &str = "apply it with `ferryx hub stop` and `ferryx hub start` (terminals keep running), then check `ferryx hub status`; a home platform change (--home) applies when the Ferryx daemon next starts";

/// Checks a pasted bot token's shape and stores it as the hub secret. The error never quotes
/// the value.
fn store_telegram_token(raw: &str, home: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let token = raw.trim();
    if token.is_empty() {
        return Err("no token on stdin; nothing was stored".to_owned());
    }
    if !ferryx_hub::chat::telegram::plausible_token(token) {
        return Err("that is not a Telegram bot token (<bot id>:<secret> from @BotFather); nothing was stored".to_owned());
    }
    ferryx_hub::config::store_secret_at(ferryx_hub::chat::telegram::TOKEN_KEY, token, home)
        .map_err(|error| error.to_string())
}

/// The hub env entries `set-owner` writes: the owner's numeric id, and with `home` the home
/// platform.
fn telegram_owner_entries(id: &str, home: bool) -> Result<std::collections::BTreeMap<String, String>, String> {
    let Some(id) = ferryx_hub::config::telegram_owner_from(id) else {
        return Err("the owner is a numeric Telegram user id (ask @userinfobot); nothing was set".to_owned());
    };
    let mut entries = std::collections::BTreeMap::from([("FERRYX_HUB_TELEGRAM_OWNER".to_owned(), id)]);
    if home {
        entries.insert("OMON_HOME_PLATFORM".to_owned(), "telegram".to_owned());
    }
    Ok(entries)
}

/// Exit code for a control reply. A `"status":"failed"` reply is a failure, so the cutover
/// script never boots omo out after a start that was not persisted, and rollback never loads
/// omo after a stop that did not take. `--check` also needs `"healthy":true`.
#[cfg(any(unix, test))]
fn control_exit_code(reply: &str, check: bool) -> i32 {
    let ok = if check {
        ferryx_hub::control::reply_healthy(reply)
    } else {
        ferryx_hub::control::reply_ok(reply)
    };
    if ok {
        0
    } else {
        1
    }
}

fn hub_control(op: ferryx_hub::control::ControlOp, check: bool) -> i32 {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let path = ferryx_hub::control::control_socket(&home);
    #[cfg(unix)]
    {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("runtime: {error}");
                return 1;
            }
        };
        runtime.block_on(async move {
            match ferryx_hub::control::send_control(&path, op.clone()).await {
                Ok(reply) => {
                    println!("{}", reply.trim());
                    // stdout stays one JSON line for scripts; the standby hint goes beside it.
                    if let Some(line) = status_hint_line(op, &reply) {
                        eprintln!("{line}");
                    }
                    // Informational only: a warning never changes the exit code.
                    for warning in ferryx_hub::control::reply_warnings(&reply) {
                        eprintln!("warning {warning}");
                    }
                    control_exit_code(&reply, check)
                }
                Err(error) => {
                    eprintln!("hub control: {error}");
                    eprintln!("the daemon was not restarted, so live PTY sessions were left running");
                    1
                }
            }
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (op, path, check);
        eprintln!("hub control uses a unix socket");
        1
    }
}

/// Why the desktop's hub start over the control socket did not start the hub.
#[derive(Debug, thiserror::Error)]
pub enum HubControlStartError {
    /// No hub answers on the control socket (the daemon has not opened it).
    #[error("the supervisor hub is not reachable on its control socket: {0}")]
    Unreachable(String),
    /// The hub answered and refused (handed over, or the stop flag was not cleared).
    #[error("{0}")]
    Refused(String),
    /// This platform has no unix control socket.
    #[error("hub control uses a unix socket, which this platform does not have")]
    Unsupported,
}

impl HubControlStartError {
    /// The stable wire code a refusal carries.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unreachable(_) => "SUPERVISOR_UNAVAILABLE",
            Self::Refused(_) => "INVALID_STATE",
            Self::Unsupported => "UNSUPPORTED",
        }
    }
}

/// `ferryx hub start` for the desktop's setup card: the same `start` line on the hub control
/// socket, never a daemon restart. Returns whether this call started the hub, as
/// [`start_supervisor`] does: `false` when the `status` read first already saw it running.
/// Blocking (it runs its own runtime); call it through `crate::ipc::run_blocking`.
pub fn start_hub_over_control_socket() -> Result<bool, HubControlStartError> {
    let path = ferryx_hub::control::control_socket(&home_dir());
    #[cfg(unix)]
    {
        use ferryx_hub::control::{reply_ok, send_control, ControlOp};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| HubControlStartError::Unreachable(error.to_string()))?;
        runtime.block_on(async move {
            let unreachable = |error: HubError| HubControlStartError::Unreachable(error.to_string());
            let status = send_control(&path, ControlOp::Status).await.map_err(unreachable)?;
            let was_running = serde_json::from_str::<Value>(status.trim())
                .ok()
                .and_then(|value| value.get("running").and_then(Value::as_bool))
                .unwrap_or(false);
            let reply = send_control(&path, ControlOp::Start).await.map_err(unreachable)?;
            if !reply_ok(&reply) {
                let message = serde_json::from_str::<Value>(reply.trim())
                    .ok()
                    .and_then(|value| value.get("error").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_else(|| "the hub refused to start".to_owned());
                return Err(HubControlStartError::Refused(message));
            }
            tracing::info!(started = !was_running, "supervisor hub start requested by the desktop");
            Ok(!was_running)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(HubControlStartError::Unsupported)
    }
}

/// The plain-text `status_hint` line `hub status` prints on standby, naming the holder and this
/// machine's pairing to it (`supervisor_lease.holderPairing`, e.g. "not paired to holder").
#[cfg(any(unix, test))]
fn status_hint_line(op: ferryx_hub::control::ControlOp, reply: &str) -> Option<String> {
    if op != ferryx_hub::control::ControlOp::Status {
        return None;
    }
    let hint = ferryx_hub::control::reply_status_hint(reply)?;
    let value = serde_json::from_str::<Value>(reply.trim()).ok();
    let field = |key: &str| {
        value.as_ref().and_then(|value| value["supervisor_lease"][key].as_str().map(str::to_owned))
    };
    Some(match (field("holderPairing"), field("holderPairingReason")) {
        (Some(pairing), Some(reason)) => format!("status_hint {hint}; holder pairing: {pairing} ({reason})"),
        (Some(pairing), None) => format!("status_hint {hint}; holder pairing: {pairing}"),
        _ => format!("status_hint {hint}"),
    })
}

/// The `status` reply with `pairing` (see [`holder_pairing_state`]) next to
/// `supervisor_lease.holderPaired`, and `holderPairingReason` when the owner has a fix to make
/// (see [`holder_pairing_reason`]).
#[cfg(any(unix, test))]
fn with_holder_pairing(mut report: Value, pairing: &str, reason: Option<&str>) -> Value {
    if let Some(lease) = report.get_mut("supervisor_lease").and_then(Value::as_object_mut) {
        lease.insert("holderPairing".into(), json!(pairing));
        if let Some(reason) = reason {
            lease.insert("holderPairingReason".into(), json!(reason));
        }
    }
    report
}

/// Every hub task in this daemon: the generation (Slack, cron, HTTP, watchers) and the control
/// listener. A handover commit retires it from a synchronous callback.
static HUB_TASKS: ferryx_hub::lifecycle::TaskRegistry = ferryx_hub::lifecycle::TaskRegistry::new();

/// The opened hub and its running generation, for the desktop's Supervisor view.
type SupervisorView = (Arc<Hub>, Arc<tokio::sync::Mutex<Option<Generation>>>);

/// A swappable process-wide value. Under `cfg(test)` each test thread has its own, so tests
/// drive the product's accessors without sharing state with tests running beside them.
#[cfg(not(test))]
type Slot<T> = std::sync::RwLock<Option<T>>;
#[cfg(test)]
type Slot<T> = std::thread::LocalKey<std::cell::RefCell<Option<T>>>;

#[cfg(not(test))]
fn slot_get<T: Clone>(slot: &'static Slot<T>) -> Option<T> {
    slot.read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(not(test))]
fn slot_set<T>(slot: &'static Slot<T>, value: Option<T>) {
    *slot.write().unwrap_or_else(|e| e.into_inner()) = value;
}

#[cfg(test)]
fn slot_get<T: Clone + 'static>(slot: &'static Slot<T>) -> Option<T> {
    slot.with(|value| value.borrow().clone())
}

#[cfg(test)]
fn slot_set<T: 'static>(slot: &'static Slot<T>, value: Option<T>) {
    slot.with(|current| *current.borrow_mut() = value);
}

/// Declares a [`Slot`], empty until set.
macro_rules! hub_slot {
    ($(#[$meta:meta])* $name:ident: $ty:ty) => {
        $(#[$meta])*
        #[cfg(not(test))]
        static $name: Slot<$ty> = std::sync::RwLock::new(None);
        #[cfg(test)]
        thread_local! {
            $(#[$meta])*
            static $name: std::cell::RefCell<Option<$ty>> = const { std::cell::RefCell::new(None) };
        }
    };
}

hub_slot! {
    /// The opened hub and its running generation, for the desktop's Supervisor view. Swappable:
    /// a promotion that imports a staged hub database replaces the hub (see [`promote_generation`]).
    SUPERVISOR_VIEW: SupervisorView
}

hub_slot! {
    /// The autonomy service over the current hub's stores (with its recovery scheduler, session
    /// tools and paired-host fleet). Swapped with the hub: see [`panel_autonomy::install`].
    PANEL_AUTONOMY: panel_autonomy::Installed
}

/// The current hub and running slot, `None` until this daemon opened the hub.
fn supervisor_view() -> Option<SupervisorView> {
    slot_get(&SUPERVISOR_VIEW)
}

/// What a start needs besides the running slot, swapped together with [`SUPERVISOR_VIEW`].
fn supervisor_launch() -> Option<HubLaunch> {
    slot_get(&SUPERVISOR_LAUNCH)
}

/// Publishes the hub and launch inputs the view, the phone and control.sock act on.
fn publish_hub(launch: &HubLaunch, running: &Arc<tokio::sync::Mutex<Option<Generation>>>) {
    slot_set(&SUPERVISOR_VIEW, Some((Arc::clone(&launch.hub), Arc::clone(running))));
    slot_set(&SUPERVISOR_LAUNCH, Some(launch.clone()));
}

/// What opening a parked hub needs: the daemon and the hub config `start` read.
#[derive(Clone)]
struct HubInputs {
    server: Arc<DaemonServer>,
    config: HubConfig,
}

hub_slot! {
    /// Set once `start` ran: from then on a hub that is not open is parked (see [`ensure_open`]).
    HUB_INPUTS: HubInputs
}

/// The tasks an open hub runs besides its generation and the control listener: the checkpoint
/// publisher and the lease client with its followers. Aborted when the hub parks again.
static BOOT_TASKS: ferryx_hub::lifecycle::TaskRegistry = ferryx_hub::lifecycle::TaskRegistry::new();

/// Serializes opening and parking the hub.
static HUB_TRANSITION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether the hub is parked: `start` ran, but nothing (login PATH, database, publisher, lease
/// client) is open until `hub start` or a supervisor surface needs it.
fn hub_parked() -> bool {
    supervisor_view().is_none() && slot_get(&HUB_INPUTS).is_some() && !HUB_TASKS.is_retired()
}

/// How long a parked hub whose open failed is left alone before a supervisor surface (a GUI
/// poll) tries to open it again. An explicit `hub start` retries at once.
const OPEN_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

hub_slot! {
    /// When the last attempt to open the hub failed; cleared by an open that succeeded.
    OPEN_FAILED_AT: tokio::time::Instant
}

/// Opens a parked hub the way a daemon start opens it (still stopped), for a supervisor
/// surface. A no-op when the hub is open, was handed over, or `start` never ran, and within
/// [`OPEN_RETRY_AFTER`] of a failed open.
async fn ensure_open() {
    ensure_open_with(false, open_hub).await;
}

/// [`ensure_open`] for `hub start`: a failed open is retried at once.
#[cfg(unix)]
async fn ensure_open_now() {
    ensure_open_with(true, open_hub).await;
}

/// [`ensure_open`] through `open`. The parked check is repeated under [`HUB_TRANSITION`], so a
/// caller that waited behind the boot decision or another open finds the hub open and opens
/// nothing.
async fn ensure_open_with<O, F>(retry_now: bool, open: O)
where
    O: FnOnce(Arc<DaemonServer>, HubConfig) -> F,
    F: std::future::Future<Output = Result<(), String>>,
{
    if !hub_parked() {
        return;
    }
    if !retry_now && slot_get(&OPEN_FAILED_AT).is_some_and(|at| at.elapsed() < OPEN_RETRY_AFTER) {
        return;
    }
    let _transition = HUB_TRANSITION.lock().await;
    let Some(inputs) = slot_get(&HUB_INPUTS).filter(|_| hub_parked()) else {
        return;
    };
    let _ = note_open(open(inputs.server, inputs.config).await);
}

/// Records how an open of the hub ended (see [`OPEN_FAILED_AT`]) and passes the result on.
fn note_open(opened: Result<(), String>) -> Result<(), String> {
    match &opened {
        Ok(()) => slot_set(&OPEN_FAILED_AT, None),
        Err(error) => {
            tracing::warn!(%error, "the hub did not open; it stays parked");
            slot_set(&OPEN_FAILED_AT, Some(tokio::time::Instant::now()));
        }
    }
    opened
}

/// Parks the hub after `hub stop`: the lease client, its followers and the checkpoint
/// publisher end and the database closes, so only the control listener stays. The hub stays
/// open under FERRYX_HUB=on, while a generation runs (a start won the race), and on a machine
/// that may follow another holder (see [`follows_holder`]).
#[cfg(unix)]
async fn park() {
    if std::env::var("FERRYX_HUB").ok().as_deref() == Some("on") {
        return;
    }
    let _transition = HUB_TRANSITION.lock().await;
    let (Some((hub, running)), Some(inputs)) = (supervisor_view(), slot_get(&HUB_INPUTS)) else {
        return;
    };
    if HUB_TASKS.is_retired() || running.lock().await.is_some() || follows_holder(&boot_lease_facts().await) {
        return;
    }
    BOOT_TASKS.abort_all();
    *LEASE_HANDLE.write().unwrap_or_else(|e| e.into_inner()) = None;
    install_lease_stop(None);
    set_lease_gate(None);
    install_holder_gate(None);
    crate::agent_control::fence::install_source(None);
    inputs.server.handover_manager.set_supervisor_lease(None);
    panel_autonomy::uninstall();
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    ferryx_hub::storage::close_fully(&hub.pool).await;
    tracing::info!("ferryx hub is parked until hub start");
}

/// Whether a machine with a stopped hub may still follow another machine's supervisor lease:
/// enrolled, and not known to be its account's only lease machine. Its stopped hub stays open
/// so the lease client keeps naming the holder that pane observations are forwarded to.
fn follows_holder(facts: &BootLeaseFacts) -> bool {
    facts.enrolled && facts.persisted.as_ref().is_none_or(|lease| lease.account_machine_count != Some(1))
}

/// The hub database `config` names (else the default).
fn hub_database(config: &HubConfig) -> std::path::PathBuf {
    config.database_path.clone().unwrap_or_else(ferryx_hub::hub::default_database_path)
}

/// The database of the hub `start` parked.
fn parked_database() -> std::path::PathBuf {
    hub_database(&slot_get(&HUB_INPUTS).map(|inputs| inputs.config).unwrap_or_default())
}

/// The existing hub database on a short-lived connection without migrations, `None` when there
/// is none or it cannot be opened. The caller closes it with [`ferryx_hub::storage::close_fully`].
async fn existing_pool(database: &std::path::Path) -> Option<ferryx_hub::goals::SqlitePool> {
    match ferryx_hub::storage::connect_existing(database).await {
        Ok(pool) => Some(pool),
        Err(error) => {
            tracing::debug!(%error, path = %database.display(), "hub database was not opened");
            None
        }
    }
}

/// The persisted `hub_stopped` flag, read without opening the hub. A missing or unreadable
/// database counts as stopped, as [`ferryx_hub::control::is_stopped`] fails closed.
async fn stored_stop(database: &std::path::Path) -> bool {
    let Some(pool) = existing_pool(database).await else {
        return true;
    };
    let stopped = ferryx_hub::control::is_stopped(&pool).await.unwrap_or(true);
    ferryx_hub::storage::close_fully(&pool).await;
    stopped
}

/// Puts back `hub_stopped=0` after stopping a predecessor's hub persisted a stop.
#[cfg(unix)]
async fn restore_running(database: &std::path::Path) {
    let Some(pool) = existing_pool(database).await else {
        return;
    };
    if let Err(error) = ferryx_hub::control::clear_stopped(&pool).await {
        tracing::warn!(%error, "hub_stopped was not restored after stopping the previous hub");
    }
    ferryx_hub::storage::close_fully(&pool).await;
}

/// Supervisor input lines the snapshot carries, newest first.
const SUPERVISOR_ACTIONS_MAX: usize = 50;

/// What the desktop shows about supervision: whether the hub runs, the lanes it drives, the
/// panes it watches, and the recent input it typed (or was refused). Only owner-socket input
/// counts: the hub and agents on this machine's control socket. A phone or browser device
/// typing over the gateway is a person, not the supervisor.
pub async fn supervisor_snapshot(state: &RemoteGatewayState) -> Value {
    ensure_open().await;
    let actions: Vec<_> = state
        .agent_control_audit
        .recent()
        .into_iter()
        .rev()
        .filter(|record| {
            record.is_input()
                && record.device_id == "owner"
                && !relayed_from_a_person(record.request_id.as_deref())
        })
        .take(SUPERVISOR_ACTIONS_MAX)
        .collect();
    let Some((hub, running)) = supervisor_view() else {
        #[cfg(test)]
        let test_hub = state.supervisor_test_hub.read().clone();
        #[cfg(test)]
        if let Some((pool, _)) = test_hub {
            let lease = live_lease(Some(&pool)).await;
            return json!({ "hub": snapshot_hub(json!({ "available": true, "running": true, "error": null }), &lease), "lanes": [], "watched": [], "actions": actions, "supervisor": unified_snapshot(&pool).await, "setup": snapshot_setup_unless_standby(&pool).await });
        }
        let lease = live_lease(None).await;
        return json!({ "hub": snapshot_hub(json!({ "available": false, "running": false, "error": null }), &lease), "lanes": [], "watched": [], "actions": actions, "supervisor": null, "setup": null });
    };
    // A daemon that handed the hub to its successor no longer drives anything.
    let running = running.lock().await.is_some() && !HUB_TASKS.is_retired();
    let lanes = ferryx_hub::lanes::supervised::supervised_lanes(&hub.pool).await;
    let watched = ferryx_hub::lanes::supervised::watched_local_sessions(&hub.pool).await;
    let error = lanes.as_ref().err().or(watched.as_ref().err()).map(ToString::to_string);
    let lease = live_lease(Some(&hub.pool)).await;
    let config_owner = supervisor_launch().and_then(|launch| launch.config.owner_telegram_id.clone());
    let telegram = snapshot_telegram(&hub.pool, &telegram_setup(config_owner).await).await;
    json!({
        "hub": snapshot_hub(json!({ "available": true, "running": running, "error": error, "telegram": telegram }), &lease),
        "lanes": lanes.unwrap_or_default(),
        "watched": watched.unwrap_or_default(),
        "actions": actions,
        "supervisor": unified_snapshot(&hub.pool).await,
        "setup": snapshot_setup_unless_standby(&hub.pool).await,
    })
}

/// The snapshot's `hub.telegram` object (camelCase), null when no Telegram bot token is set:
/// whether the owner id is set, whether the connector runs and polls, the HTTP 409 hint and
/// how many Telegram messages are held as uncertain. No token and no message text.
async fn snapshot_telegram(pool: &ferryx_hub::goals::SqlitePool, setup: &TelegramSetup) -> Value {
    if !setup.token {
        return Value::Null;
    }
    let owner = setup.owner.is_some();
    #[cfg(feature = "hub-telegram")]
    let status = ferryx_hub::chat::telegram::connector_status();
    #[cfg(not(feature = "hub-telegram"))]
    let status = ferryx_hub::chat::telegram::ConnectorStatus::default();
    let held = ferryx_hub::chat::telegram::uncertain_rows(pool).await.unwrap_or(0);
    json!({
        "configured": true,
        "owner": owner,
        "running": status.running,
        "polling": status.polling,
        "conflict": status.conflict,
        "lastError": status.last_error,
        "uncertainOutbox": held,
    })
}

/// The snapshot's `setup` field. Null on standby: setup runs on the lease holder only.
async fn snapshot_setup_unless_standby(pool: &ferryx_hub::goals::SqlitePool) -> Value {
    if standby_refusal().is_some() {
        return Value::Null;
    }
    setup::snapshot_setup(pool).await
}

/// The snapshot's `hub` object: `base` plus the supervisor lease fields (camelCase), among
/// them `holderPaired`, and next to it `holderPairing` (`"paired"`, `"not paired to holder"`
/// or `"no holder"`).
fn snapshot_hub(mut base: Value, lease: &ferryx_hub::control::LiveLease) -> Value {
    if let (Some(hub), Ok(Value::Object(fields))) = (base.as_object_mut(), serde_json::to_value(lease)) {
        hub.extend(fields);
        hub.insert("holderPairing".into(), json!(holder_pairing_state()));
        if let Some(reason) = holder_pairing_reason() {
            hub.insert("holderPairingReason".into(), json!(reason));
        }
    }
    base
}

/// The hub also relays a person's own words into panes over the owner socket: a Slack approval
/// click, a chat message, a reply in a lane thread. Those are the person typing, not the supervisor.
fn relayed_from_a_person(request_id: Option<&str>) -> bool {
    ferryx_hub::goals::turns::relayed_from_a_person(request_id)
}

/// Coalesces raw typing into bursts: at most one admitted note per pane per
/// `HUMAN_TYPING_WINDOW_MS`.
#[derive(Default)]
struct KeystrokeBursts {
    recorded_at: parking_lot::Mutex<std::collections::HashMap<String, u64>>,
}

impl KeystrokeBursts {
    fn admit(&self, session_id: &str, now_ms: u64) -> bool {
        let window = crate::agent_control::policy::HUMAN_TYPING_WINDOW_MS;
        let mut recorded = self.recorded_at.lock();
        // Only stamps inside the window can still coalesce, so the map stays as small as the
        // set of panes typed into just now.
        recorded.retain(|_, at| now_ms.saturating_sub(*at) < window);
        if recorded.contains_key(session_id) {
            return false;
        }
        recorded.insert(session_id.to_owned(), now_ms);
        true
    }
}

static KEYSTROKE_BURSTS: std::sync::LazyLock<KeystrokeBursts> = std::sync::LazyLock::new(KeystrokeBursts::default);

/// One human_correction turn, with no text, for the first note of a typing burst on a lane's
/// pane. Returns whether a turn was recorded.
async fn record_human_keystrokes(
    pool: &ferryx_hub::goals::SqlitePool,
    bursts: &KeystrokeBursts,
    session_id: &str,
    now_ms: u64,
) -> Result<bool, HubError> {
    if !bursts.admit(session_id, now_ms) {
        return Ok(false);
    }
    Ok(ferryx_hub::goals::turns::record_keystroke_turn(pool, session_id).await?.is_some())
}

/// The live lane whose pane is `session_id` on the paired host `host_id`. A pane id is only
/// unique on its own machine, so a standby's forwarded note matches the lane the holder bound
/// under that host, never a lane of the holder's own panes.
async fn lane_of_host_session(
    pool: &ferryx_hub::goals::SqlitePool,
    host_id: &str,
    session_id: &str,
) -> Result<Option<String>, HubError> {
    for lane in ferryx_hub::lanes::supervised::supervised_lanes(pool).await? {
        if lane.session_id.as_deref() != Some(session_id) {
            continue;
        }
        if ferryx_hub::lanes::state::lane_host(pool, &lane.key).await?.as_deref() == Some(host_id) {
            return Ok(Some(lane.key));
        }
    }
    Ok(None)
}

/// [`record_human_keystrokes`] for a standby's pane: the burst and the lane are those of
/// `session_id` on the paired host `host_id`.
async fn record_forwarded_keystrokes(
    pool: &ferryx_hub::goals::SqlitePool,
    bursts: &KeystrokeBursts,
    host_id: &str,
    session_id: &str,
    now_ms: u64,
) -> Result<bool, HubError> {
    if !bursts.admit(&format!("{host_id} {session_id}"), now_ms) {
        return Ok(false);
    }
    let Some(lane_key) = lane_of_host_session(pool, host_id, session_id).await? else {
        return Ok(false);
    };
    ferryx_hub::goals::turns::record_turn(pool, &lane_key, ferryx_hub::goals::TurnOrigin::HumanCorrection, None, None)
        .await?;
    Ok(true)
}

/// A person typed raw keys into `session_id`. When the pane belongs to a lane, the hub records
/// one human_correction turn per typing burst. The keys themselves are never stored.
pub(crate) fn note_lane_keystrokes(session_id: &str, now_ms: u64) {
    if drop_observation_on_standby("keystrokes", || {
        json!({ "kind": "keystrokes", "sessionId": session_id, "nowMs": now_ms })
    }) {
        return;
    }
    let Some((hub, _)) = supervisor_view() else { return };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    let pool = hub.pool.clone();
    let session_id = session_id.to_owned();
    runtime.spawn(async move {
        if let Err(error) = record_human_keystrokes(&pool, &KEYSTROKE_BURSTS, &session_id, now_ms).await {
            tracing::warn!(%error, session_id = %session_id, "a human typing turn was not recorded");
        }
    });
}

/// The pane, request id and raw words of a send or answer; `None` for any other op.
fn control_turn(op: &AgentControlOp) -> Option<(&str, Option<&str>, String)> {
    let (session_id, request_id) = match op {
        AgentControlOp::Send { session_id, request_id, .. } | AgentControlOp::Answer { session_id, request_id, .. } => {
            (session_id.as_str(), request_id.as_deref())
        }
        _ => return None,
    };
    // The raw words: `turns::excerpt` redacts secrets before it caps the length. The audit
    // line is already cut, so a secret straddling its cut would slip past redaction.
    let text = match op {
        AgentControlOp::Send { text, .. } => text.clone(),
        AgentControlOp::Answer { answer, .. } => match &answer.custom_text {
            Some(text) => text.clone(),
            None => crate::agent_control::policy::audit_text(op).unwrap_or_default(),
        },
        _ => String::new(),
    };
    Some((session_id, request_id, text))
}

/// The turn an accepted agent-control send drove on a lane's pane: a person's relayed words
/// (chat, lane-thread reply, Slack approval) as human_correction, a `hub-goal-*` supervisor
/// send as supervisor_proposal. Other request ids record nothing.
async fn record_control_turn(pool: &ferryx_hub::goals::SqlitePool, op: &AgentControlOp) -> Result<bool, HubError> {
    let Some((session_id, request_id, text)) = control_turn(op) else {
        return Ok(false);
    };
    Ok(ferryx_hub::goals::turns::record_send_turn(pool, session_id, request_id, &text).await?.is_some())
}

/// [`record_control_turn`] for a standby's pane: the lane of `session_id` on the paired host
/// `host_id`.
async fn record_forwarded_control_turn(
    pool: &ferryx_hub::goals::SqlitePool,
    host_id: &str,
    op: &AgentControlOp,
) -> Result<bool, HubError> {
    let Some((session_id, request_id, text)) = control_turn(op) else {
        return Ok(false);
    };
    let Some(origin) = ferryx_hub::goals::turns::origin_for_request_id(request_id) else {
        return Ok(false);
    };
    let Some(lane_key) = lane_of_host_session(pool, host_id, session_id).await? else {
        return Ok(false);
    };
    ferryx_hub::goals::turns::record_turn(pool, &lane_key, origin, Some(&text), None).await?;
    Ok(true)
}

/// Called after an agent-control mutation succeeded. Records the lane turn it drove, if any.
pub(crate) fn note_agent_control_input(op: &AgentControlOp) {
    let request_id = op.mutation_request_id();
    if ferryx_hub::goals::turns::origin_for_request_id(request_id.as_deref()).is_none() {
        return;
    }
    // The goal loop (`hub-goal-*`) and the supervisor dispatcher (`sv-*`) record their own
    // turn once the pane is seen starting it.
    if ferryx_hub::goals::turns::records_own_turn(request_id.as_deref()) {
        return;
    }
    if drop_observation_on_standby("agent control input", || {
        json!({ "kind": "agentControlInput", "op": op })
    }) {
        return;
    }
    let Some((hub, _)) = supervisor_view() else { return };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    let pool = hub.pool.clone();
    let op = op.clone();
    runtime.spawn(async move {
        if let Err(error) = record_control_turn(&pool, &op).await {
            tracing::warn!(%error, "a lane turn was not recorded");
        }
    });
}

/// A worker's ordinary report for its own supervisor goal, from the daemon's agent-state
/// socket (`supervisorReport`): handed to the goal's wake service through the hub's lane
/// event path ([`ferryx_hub::lanes::dispatch::report_from_worker`]). The reply is one JSON
/// value: `{ok:true, ...}` or `{ok:false, code, message}`.
pub async fn supervisor_worker_report((session_id, event_id, body): (String, String, String)) -> Value {
    // On standby the worker's report goes to the holder, which supervises its goal.
    if let Some(holder) = current_holder() {
        let observation = json!({ "kind": "workerReport", "sessionId": session_id, "eventId": event_id, "body": body });
        let hosts = holder_link::DaemonPairedHosts(DaemonClient::new());
        return match holder_link::LINK
            .forward(&holder, &hosts, &holder_link::AccountService, holder_observe(observation))
            .await
        {
            Ok(answer) => answer,
            Err(refusal) => {
                note_dropped("worker report", &holder);
                let (holder_machine_id, holder_label) = refusal.holder.clone().unwrap_or_default();
                json!({"ok": false, "code": refusal.code, "message": refusal.message,
                    "holderMachineId": holder_machine_id, "holderLabel": holder_label})
            }
        };
    }
    ensure_open().await;
    let Some((hub, _)) = supervisor_view() else {
        return json!({"ok": false, "code": "SUPERVISOR_UNAVAILABLE", "message": "the supervisor hub is not open in this daemon"});
    };
    match ferryx_hub::lanes::dispatch::report_from_worker(
        &hub.pool,
        &generation_runtime(),
        ferryx_hub::agent_control::LOCAL_HOST_ID,
        &session_id,
        &event_id,
        &body,
    )
    .await
    {
        Ok(report) => {
            let mut value = json!(report);
            value["ok"] = json!(true);
            // The owner reads the report in the app transcript: one supervisor row per report,
            // keyed by its wake event so a replayed report never stores a second copy.
            let stored = ferryx_hub::supervisor::transcript::store_report(
                &hub.pool,
                &report.wake_event_id,
                &body,
                ferryx_hub::supervisor::transcript::now_ms(),
            )
            .await;
            if let Err(failure) = stored {
                tracing::warn!(%failure, "a worker report was not stored in the app transcript");
            }
            value
        }
        Err(error) => json!({"ok": false, "code": error.code(), "message": error.to_string()}),
    }
}

/// True once this daemon opened the hub, or parked it until a surface needs it, so the
/// Supervisor view has lanes to show.
pub fn supervisor_available() -> bool {
    supervisor_view().is_some() || hub_parked()
}

/// Tells every Supervisor view to read again after a worker report was accepted and stored.
/// A refused report (`ok: false`) stored nothing, so it announces nothing. Returns whether it did.
pub fn announce_worker_report(state: &RemoteGatewayState, reply: &Value) -> bool {
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "supervisorReport": true }),
    );
    true
}

hub_slot! {
    /// What a start needs besides the running slot: the hub, its config and its bridge.
    SUPERVISOR_LAUNCH: HubLaunch
}

/// Why the hub was not started.
#[derive(Debug, thiserror::Error)]
pub enum HubStartError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("this daemon handed the hub over to its successor")]
    HandedOver,
    #[error("hub start was not persisted: {0}")]
    Storage(String),
    /// Another machine holds the supervisor lease; this daemon stays on standby.
    #[error("another machine runs the supervisor")]
    Standby {
        holder_machine_id: Option<String>,
        holder_label: Option<String>,
    },
}

/// Clears the persisted stop and runs a generation unless one already runs. Returns whether
/// this call started it. `hub start` on the control socket and a paired phone both land here.
async fn start_generation(
    running: &tokio::sync::Mutex<Option<Generation>>,
    launch: &HubLaunch,
) -> Result<bool, HubStartError> {
    let lease = lease_gate();
    gated_start(running, &launch.hub.pool, lease.as_deref(), || open_generation(launch)).await
}

/// The supervisor lease as the hub start gate sees it. `None` (no lease client) is today's
/// unleased behaviour: every start runs.
#[async_trait]
trait LeaseGate: Send + Sync {
    /// Holder or Provisional, re-checked against both clocks now.
    fn allows_hub(&self) -> bool;
    fn current_role(&self) -> crate::daemon::supervisor_lease_role::Role;
    /// One non-forced acquire; the role once it settled, `None` when the client ended.
    async fn try_acquire(&self) -> Option<crate::daemon::supervisor_lease_role::Role>;
    /// Holder-now check for side effects (chat sends, goal settles); Provisional counts.
    fn may_act_now(&self) -> bool {
        self.allows_hub()
    }
    /// What is left of the previous holder's lease (+5s) after a takeover; Slack waits it out.
    fn takeover_wait(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    /// Seconds left on the held grant; 0 without an expiring grant.
    fn lease_expires_in(&self) -> u64 {
        0
    }
    /// How long a standby has known no holder; `None` while it knows one or runs the hub.
    fn no_holder_for(&self) -> Option<std::time::Duration> {
        None
    }
    /// The relay's newest list of account machines that speak the lease protocol.
    fn lease_peers(&self) -> Option<crate::daemon::supervisor_lease_client::LeasePeers> {
        None
    }
    /// The grant held right now, carried into a client rebound to a replaced relay.
    fn live_grant(&self) -> Option<crate::daemon::supervisor_lease_client::LiveGrant> {
        None
    }
    /// Why no relay can arbitrate the lease (code, message), reported as a status problem;
    /// `None` with a lease client or while the relay client is only being restored.
    fn unavailable(&self) -> Option<(&'static str, &'static str)> {
        None
    }
}

/// Status code: an enrolled machine whose remote gateway mode is not Relay has no relay to
/// arbitrate its lease (status problem "lease unavailable: relay mode off").
const LEASE_RELAY_MODE_OFF: &str = "RELAY_MODE_OFF";

/// The lease of a machine that needs one (enrolled, or capability latched) while no relay
/// client exists: Standby, or Provisional once [`BOOT_UNREACHABLE_AFTER`] passed and the
/// persisted provisional rule allows it. Never a holder with fence 0. Replaced by the real
/// lease client when a relay is published (see `follow_relay`).
///
/// [`BOOT_UNREACHABLE_AFTER`]: crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER
struct PendingLease {
    /// The role the provisional rule gives a boot that cannot reach the relay.
    unreachable_role: crate::daemon::supervisor_lease_role::Role,
    provisional: std::sync::atomic::AtomicBool,
    /// Whether the remote gateway mode is not Relay (read at each status).
    relay_mode_off: Box<dyn Fn() -> bool + Send + Sync>,
}

impl PendingLease {
    fn new(
        persisted: &crate::daemon::supervisor_lease_role::PersistedLease,
        relay_mode_off: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        Self {
            unreachable_role: crate::daemon::supervisor_lease_role::boot_unreachable_role(persisted),
            provisional: std::sync::atomic::AtomicBool::new(false),
            relay_mode_off,
        }
    }

    /// The boot wait passed without a relay client: applies the provisional rule. True when
    /// this machine may now run the hub provisionally.
    fn relay_unreachable(&self) -> bool {
        let provisional = self.unreachable_role == crate::daemon::supervisor_lease_role::Role::Provisional;
        self.provisional.store(provisional, std::sync::atomic::Ordering::SeqCst);
        provisional
    }
}

#[async_trait]
impl LeaseGate for PendingLease {
    fn allows_hub(&self) -> bool {
        self.provisional.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn current_role(&self) -> crate::daemon::supervisor_lease_role::Role {
        if self.allows_hub() {
            crate::daemon::supervisor_lease_role::Role::Provisional
        } else {
            crate::daemon::supervisor_lease_role::Role::standby_unknown()
        }
    }

    /// No relay to ask: the role stays what the provisional rule gave.
    async fn try_acquire(&self) -> Option<crate::daemon::supervisor_lease_role::Role> {
        Some(self.current_role())
    }

    fn unavailable(&self) -> Option<(&'static str, &'static str)> {
        (self.relay_mode_off)().then_some((LEASE_RELAY_MODE_OFF, "relay mode off"))
    }
}

/// What boot reads to decide whether this machine needs the lease: whether it is enrolled in
/// an account, and its persisted lease state.
struct BootLeaseFacts {
    enrolled: bool,
    persisted: Option<crate::daemon::supervisor_lease_role::PersistedLease>,
}

/// Reads [`BootLeaseFacts`] from this machine's data directory.
async fn boot_lease_facts() -> BootLeaseFacts {
    use crate::daemon::supervisor_lease_client::{lease_file_path, load_persisted};
    let enrolled = crate::ipc::run_blocking(|| Ok(crate::account::enroll_client::load_enrollment_record().is_some()))
        .await
        .unwrap_or(false);
    let persisted = load_persisted(lease_file_path()).await;
    BootLeaseFacts { enrolled, persisted }
}

/// The pending lease a boot without a relay client holds, `None` for an account-less install
/// that never saw a lease-capable relay (it runs unleased with fence 0, as before).
fn boot_pending_lease(facts: BootLeaseFacts, remote: Arc<RemoteGatewayState>) -> Option<Arc<PendingLease>> {
    let BootLeaseFacts { enrolled, persisted } = facts;
    if !crate::daemon::supervisor_lease_role::boot_requires_lease(enrolled, persisted.as_ref()) {
        return None;
    }
    let relay_mode_off =
        Box::new(move || remote.config.read().mode != crate::remote::state::RemoteNetworkMode::Relay);
    Some(Arc::new(PendingLease::new(&persisted.unwrap_or_default(), relay_mode_off)))
}

/// Waits [`BOOT_UNREACHABLE_AFTER`] for a relay client; without one the pending lease applies
/// the provisional rule and, when it allows, starts the hub through `wanted`. `follow_relay`
/// aborts this wait when it binds a relay.
///
/// [`BOOT_UNREACHABLE_AFTER`]: crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER
async fn provisional_after_boot_wait(pending: Arc<PendingLease>, wanted: tokio::sync::watch::Sender<bool>) {
    tokio::time::sleep(crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER).await;
    if pending.relay_unreachable() {
        tracing::info!("no relay client at boot: hub runs provisionally (last holder, single machine)");
        wanted.send_replace(true);
    } else {
        tracing::info!("no relay client at boot: hub stays on standby until the relay arbitrates the lease");
    }
}

#[async_trait]
impl LeaseGate for crate::daemon::supervisor_lease_client::SupervisorLeaseHandle {
    fn allows_hub(&self) -> bool {
        self.state().may_act_now()
    }

    fn current_role(&self) -> crate::daemon::supervisor_lease_role::Role {
        self.state().role()
    }

    async fn try_acquire(&self) -> Option<crate::daemon::supervisor_lease_role::Role> {
        self.acquire(false).await
    }

    fn takeover_wait(&self) -> std::time::Duration {
        self.state().takeover_wait()
    }

    fn lease_expires_in(&self) -> u64 {
        self.state().lease_expires_in()
    }

    fn no_holder_for(&self) -> Option<std::time::Duration> {
        self.state().no_holder_for()
    }

    fn lease_peers(&self) -> Option<crate::daemon::supervisor_lease_client::LeasePeers> {
        self.state().lease_peers()
    }

    fn live_grant(&self) -> Option<crate::daemon::supervisor_lease_client::LiveGrant> {
        self.state().live_grant()
    }
}

hub_slot! {
    /// The lease client this daemon runs, installed by [`start`] and rebound by [`follow_relay`].
    LEASE_GATE: Arc<dyn LeaseGate>
}

fn lease_gate() -> Option<Arc<dyn LeaseGate>> {
    slot_get(&LEASE_GATE)
}

fn set_lease_gate(gate: Option<Arc<dyn LeaseGate>>) {
    slot_set(&LEASE_GATE, gate);
}

hub_slot! {
    /// The running generation's dispatcher fence gate, for the hosts it could not reach.
    FENCE_GATE: Arc<ferryx_hub::supervisor::fence_gate::FenceGate>
}

/// The checkpoint fields of the lease status: (checkpoint id, its age in seconds, why a
/// standby would not take over), from the checkpoint state's promotion `status`.
fn checkpoint_status_fields(
    status: crate::supervisor_checkpoint::PromotionStatus,
) -> (Option<String>, Option<u64>, Option<ferryx_hub::control::PromotionBlock>) {
    let block = status
        .block_code
        .map(|code| ferryx_hub::control::PromotionBlock { code, message: status.block_reason.unwrap_or_default() });
    (status.checkpoint_id, status.checkpoint_age_secs, block)
}

/// The status `adoptable` field from this machine's adoptable archived goals
/// ([`adoptable_goals`]): absent when there are none.
fn status_adoptable(
    goals: Vec<ferryx_hub::adoption::AdoptableGoal>,
) -> Option<Vec<ferryx_hub::control::AdoptableGoal>> {
    if goals.is_empty() {
        return None;
    }
    Some(
        goals
            .into_iter()
            .map(|goal| ferryx_hub::control::AdoptableGoal {
                goal_id: goal.goal_id,
                title: goal.title,
                supervisor_id: goal.supervisor_id,
                from_machine: goal.from_machine,
            })
            .collect(),
    )
}

/// The supervisor lease as `status` and the snapshot report it. `pool` is the open hub
/// database (for checkpoint hosts it could not map); `None` before the hub opened.
async fn live_lease(pool: Option<&ferryx_hub::goals::SqlitePool>) -> ferryx_hub::control::LiveLease {
    let unmapped_hosts = match pool {
        Some(pool) => ferryx_hub::control::unmapped_hosts(pool).await,
        None => Vec::new(),
    };
    let mut lease = lease_status(lease_gate().as_deref());
    lease.unmapped_hosts = unmapped_hosts;
    lease.adoptable = status_adoptable(adoptable_goals().await);
    let peers = lease_gate().and_then(|gate| gate.lease_peers());
    if peers.is_some() {
        let hosts = crate::supervisor_move::paired_host_views().await;
        lease.machines_without_lease = machines_without_lease(peers.as_ref(), &hosts);
    }
    // Only the holder's own term pushes fences; a standby's last gate is a past term.
    if lease.role == ferryx_hub::control::LeaseRole::Holder {
        lease.unreachable_hosts = slot_get(&FENCE_GATE)
            .map(|gate| gate.unreachable_hosts())
            .unwrap_or_default()
            .into_iter()
            .map(|(host, reason)| ferryx_hub::control::UnreachableHost { host, reason })
            .collect();
    }
    lease
}

/// Account machines the relay has not seen speak `supervisorLeaseV1` (they run a daemon that
/// predates the lease and would run a supervisor of their own). Only when the relay counts
/// more account machines than lease-capable ones: the paired machine hosts it did not list are
/// named by label, and any shortfall the paired hosts cannot name is counted. Empty without a
/// relay answer carrying the list.
fn machines_without_lease(
    peers: Option<&crate::daemon::supervisor_lease_client::LeasePeers>,
    hosts: &[crate::paired_host::inventory::HostView],
) -> Vec<String> {
    use crate::paired_host::inventory::GrantScope;
    let Some(peers) = peers else {
        return Vec::new();
    };
    let total = peers.account_machine_count.map_or(0, |count| count as usize);
    let missing = total.saturating_sub(peers.capable.len());
    if missing == 0 {
        return Vec::new();
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut names: Vec<String> = hosts
        .iter()
        .filter(|host| host.grant_scope == GrantScope::Machine)
        .filter(|host| host.online)
        .filter(|host| !peers.capable.contains(&host.machine_id))
        .filter(|host| seen.insert(host.machine_id.clone()))
        .map(|host| if host.display_label.is_empty() { host.machine_id.clone() } else { host.display_label.clone() })
        .collect();
    let unnamed = missing.saturating_sub(names.len());
    if unnamed > 0 {
        names.push(format!("{unnamed} unpaired machine{}", if unnamed == 1 { "" } else { "s" }));
    }
    names
}

/// The lease fields `gate` answers (role, holder, fence, expiry), plus the pairing, drop
/// counter and checkpoint fields. No lease client: a holder with fence 0 (unleased hub).
fn lease_status(gate: Option<&dyn LeaseGate>) -> ferryx_hub::control::LiveLease {
    lease_status_with(gate, crate::supervisor_checkpoint::promotion_status(unix_now()))
}

/// [`lease_status`] with the checkpoint fields taken from `checkpoints`.
fn lease_status_with(
    gate: Option<&dyn LeaseGate>,
    checkpoints: crate::supervisor_checkpoint::PromotionStatus,
) -> ferryx_hub::control::LiveLease {
    use crate::daemon::supervisor_lease_role::Role;
    use ferryx_hub::control::{LeaseRole, LiveLease};
    let (checkpoint_id, checkpoint_age, promotion_block_reason) = checkpoint_status_fields(checkpoints);
    let mut lease = LiveLease {
        role: LeaseRole::Holder,
        holder_paired: holder_paired(),
        checkpoint_id,
        checkpoint_age,
        promotion_block_reason,
        observe_dropped: observe_dropped(),
        ..LiveLease::default()
    };
    let Some(gate) = gate else {
        return lease;
    };
    lease.lease_unavailable = gate
        .unavailable()
        .map(|(code, message)| ferryx_hub::control::PromotionBlock { code: code.to_owned(), message: message.to_owned() });
    match gate.current_role() {
        Role::Holder { fence } => {
            lease.fence = fence;
            lease.lease_expires_in = gate.lease_expires_in();
        }
        Role::Provisional => {}
        Role::Standby { holder_machine_id, holder_label, fence } => {
            lease.role = LeaseRole::Standby;
            lease.holder_machine_id = holder_machine_id;
            lease.holder_label = holder_label;
            lease.fence = fence.unwrap_or(0);
            let ttl = std::time::Duration::from_secs(crate::account::supervisor_lease::TTL_SECS);
            lease.no_holder_past_ttl = gate.no_holder_for().is_some_and(|unknown| unknown > ttl);
        }
        Role::Unleased { .. } => lease.role = LeaseRole::Unleased,
    }
    lease
}

/// The lease client's stop signal (the `wanted` watch [`follow_lease`] follows), installed by
/// [`spawn_lease_client`].
static LEASE_STOP: std::sync::RwLock<Option<Arc<tokio::sync::watch::Sender<bool>>>> =
    std::sync::RwLock::new(None);

/// Installs (or clears) the stop signal [`stand_down_now`] sends on.
pub(crate) fn install_lease_stop(stop: Option<Arc<tokio::sync::watch::Sender<bool>>>) {
    *LEASE_STOP.write().unwrap_or_else(|e| e.into_inner()) = stop;
}

/// Stands the hub down through the lease's own path: the same `false` the lease client's
/// stop sends, so [`follow_lease`] aborts the generation. A no-op without a lease client.
pub(crate) fn stand_down_now() {
    let stop = LEASE_STOP.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(stop) = stop {
        tracing::info!("supervisor fence refused; standing the hub down");
        stop.send_replace(false);
    }
}

/// The holder's Slack wait after a takeover, zero without a lease client.
fn takeover_wait() -> std::time::Duration {
    lease_gate().map_or(std::time::Duration::ZERO, |lease| lease.takeover_wait())
}

/// Spawns `future` once the previous holder's lease deadline (+5s) has passed on this
/// machine's monotonic clock, so the Slack socket and backfill and the Discord gateway of a new
/// holder never overlap the old holder's. The wait is read from the lease now, at spawn.
#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-telegram", test))]
fn spawn_after_takeover<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(ferryx_hub::holder::after_takeover(takeover_wait(), future))
}

/// The Discord gateway's spawn: like Slack's, a new holder connects only after the previous
/// holder's lease deadline (+5s), so two gateways of one bot never run at once.
#[cfg(any(feature = "hub-discord", test))]
fn spawn_discord_gateway<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    spawn_after_takeover(future)
}

/// The Telegram connector's spawn: like Discord's, a new holder polls only after the previous
/// holder's lease deadline (+5s), so two pollers of one bot never run at once (Telegram would
/// answer one of them with HTTP 409). One per hub generation; the generation's end aborts it.
#[cfg(any(feature = "hub-telegram", test))]
fn spawn_telegram_poller<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    spawn_after_takeover(future)
}

/// The owner a hub generation runs the Telegram connector for: only with a bot token and the
/// owner's numeric user id. Without a token Telegram is simply off (nothing is logged); a
/// token without an owner is reported by `hub status`.
#[cfg(any(feature = "hub-telegram", test))]
fn telegram_owner_to_serve(token_present: bool, owner: Option<&str>) -> Option<String> {
    if !token_present {
        return None;
    }
    owner.and_then(ferryx_hub::config::telegram_owner_from)
}

/// What the Telegram connector would run with now: whether a bot token resolves, and the
/// owner's numeric id. Both are read fresh, off the runtime threads, so `ferryx hub telegram
/// set-token` and `set-owner` apply at the next `ferryx hub start` without a daemon restart.
/// Always empty in a build without `hub-telegram`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TelegramSetup {
    token: bool,
    owner: Option<String>,
}

#[cfg(any(feature = "hub-telegram", test))]
const TELEGRAM_OWNER_KEY: &str = "FERRYX_HUB_TELEGRAM_OWNER";

/// `config_owner` is the hub config's owner as the daemon opened it.
async fn telegram_setup(config_owner: Option<String>) -> TelegramSetup {
    #[cfg(feature = "hub-telegram")]
    {
        tokio::task::spawn_blocking(move || TelegramSetup {
            token: ferryx_hub::chat::telegram::bot_token().is_some(),
            owner: telegram_owner_now(
                std::env::var(TELEGRAM_OWNER_KEY).ok(),
                &ferryx_hub::hub_env::read_file_env(),
                config_owner.as_deref(),
            ),
        })
        .await
        .unwrap_or_default()
    }
    #[cfg(not(feature = "hub-telegram"))]
    {
        let _ = config_owner;
        TelegramSetup::default()
    }
}

/// The owner id in the order the hub config reads it: the daemon environment, then the hub env
/// file as it is on disk now, then the config the daemon opened with. Only a numeric id counts.
#[cfg(any(feature = "hub-telegram", test))]
fn telegram_owner_now(
    process: Option<String>,
    file: &std::collections::BTreeMap<String, String>,
    config: Option<&str>,
) -> Option<String> {
    process
        .as_deref()
        .and_then(ferryx_hub::config::telegram_owner_from)
        .or_else(|| file.get(TELEGRAM_OWNER_KEY).and_then(|id| ferryx_hub::config::telegram_owner_from(id)))
        .or_else(|| config.and_then(ferryx_hub::config::telegram_owner_from))
}

/// The Telegram connector a hub generation serves with `setup`, or none: without a token
/// nothing is built and nothing is logged; a token without an owner is warned about once per
/// generation (and reported by `hub status`).
#[cfg(feature = "hub-telegram")]
fn telegram_connector(launch: &HubLaunch, setup: &TelegramSetup) -> Option<ferryx_hub::chat::telegram::Telegram> {
    let Some(owner) = telegram_owner_to_serve(setup.token, setup.owner.as_deref()) else {
        if setup.token {
            tracing::warn!(
                "a Telegram bot token is set but FERRYX_HUB_TELEGRAM_OWNER is not; the Telegram connector stays off"
            );
        }
        return None;
    };
    let control: Arc<dyn ferryx_hub::agent_control::AgentControl> = launch.bridge.clone();
    Some(ferryx_hub::chat::telegram::Telegram::new(
        launch.hub.pool.clone(),
        control,
        &owner,
        ferryx_hub::chat::telegram::Engine::Installed,
    ))
}

/// Installs the lease as the hub crate's holder predicate (chat sends, goal settles), or
/// removes it for an unleased hub.
fn install_holder_gate(lease: Option<Arc<dyn LeaseGate>>) {
    // Tests: the predicate answers only on the installing thread (as `hub_slot!` scopes the
    // other hub slots), so a standby installed by one test never gates another's sends.
    #[cfg(test)]
    let lease = lease.map(|lease| -> Arc<dyn LeaseGate> {
        Arc::new(ThreadScopedLease { lease, thread: std::thread::current().id() })
    });
    let gate = lease.map(|lease| -> ferryx_hub::holder::HolderGate { Arc::new(move || lease.may_act_now()) });
    ferryx_hub::holder::install(gate);
}

/// A lease that answers only on `thread`; every other thread sees a holder.
#[cfg(test)]
struct ThreadScopedLease {
    lease: Arc<dyn LeaseGate>,
    thread: std::thread::ThreadId,
}

#[cfg(test)]
#[async_trait]
impl LeaseGate for ThreadScopedLease {
    fn allows_hub(&self) -> bool {
        std::thread::current().id() != self.thread || self.lease.allows_hub()
    }

    fn current_role(&self) -> crate::daemon::supervisor_lease_role::Role {
        self.lease.current_role()
    }

    async fn try_acquire(&self) -> Option<crate::daemon::supervisor_lease_role::Role> {
        self.lease.try_acquire().await
    }

    fn may_act_now(&self) -> bool {
        std::thread::current().id() != self.thread || self.lease.may_act_now()
    }
}

/// The holder a standby names in a refusal; `None` when this daemon may serve (holder,
/// provisional, or no lease client at all).
fn standby_holder() -> Option<(Option<String>, Option<String>)> {
    let lease = lease_gate()?;
    if lease.may_act_now() {
        return None;
    }
    match standby_error(&lease.current_role()) {
        HubStartError::Standby { holder_machine_id, holder_label } => Some((holder_machine_id, holder_label)),
        _ => Some((None, None)),
    }
}

/// SUPERVISOR_STANDBY (409) naming the holder, when this daemon is on standby.
fn standby_refusal() -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    standby_holder().map(|(id, label)| ferryx_hub::holder::standby_failure(id.as_deref(), label.as_deref()))
}

/// The control.sock answer to an op only the lease holder may run, when this daemon is on
/// standby: `{"status":"standby","op":..,"code":"SUPERVISOR_STANDBY","holder":..}`. Report
/// intake and cron rerun approval are holder-only; reads (status, report_status) and
/// start/stop are not refused here.
#[cfg(any(unix, test))]
fn standby_control_refusal(op: &ferryx_hub::control::ControlOp) -> Option<Value> {
    use ferryx_hub::control::ControlOp;
    let name = match op {
        ControlOp::Report(_) => "report",
        ControlOp::ReportMutate(_) => "report_mutate",
        ControlOp::ReportAdopt(_) => "report_adopt",
        ControlOp::ApproveRerun(_) => "approve_rerun",
        _ => return None,
    };
    let refusal = standby_refusal()?;
    let holder = refusal.holder.clone().and_then(|(id, label)| label.or(id));
    Some(json!({
        "status": "standby",
        "op": name,
        "code": refusal.code,
        "error": refusal.message,
        "holder": holder,
    }))
}

/// The control.sock answer to `report`, `report_mutate` or `report_adopt`; a standby refuses
/// them before anything is stored. `None` for any other op.
#[cfg(any(unix, test))]
async fn report_control_reply(launch: &HubLaunch, op: &ferryx_hub::control::ControlOp) -> Option<Value> {
    use ferryx_hub::control::ControlOp;
    if let Some(refusal) = standby_control_refusal(op) {
        return Some(refusal);
    }
    let pool = &launch.hub.pool;
    Some(match op {
        ControlOp::Report(request) => {
            ferryx_hub::control::report_reply(pool, &launch.hub.owner_session().storage_key(), request).await
        }
        ControlOp::ReportMutate(request) => ferryx_hub::report_mutation::reply(pool, request).await,
        ControlOp::ReportAdopt(request) => ferryx_hub::report_adoption::reply(pool, request).await,
        _ => return None,
    })
}

/// Puts this thread's daemon on standby behind `holder` (machine id, label), or with `None`
/// back to no lease client (route tests).
#[cfg(test)]
pub(crate) fn stand_by_for_test(holder: Option<(&str, &str)>) {
    use crate::daemon::supervisor_lease_role::Role;
    struct Standby(String, String);
    #[async_trait]
    impl LeaseGate for Standby {
        fn allows_hub(&self) -> bool {
            false
        }
        fn current_role(&self) -> Role {
            Role::Standby { holder_machine_id: Some(self.0.clone()), holder_label: Some(self.1.clone()), fence: Some(1) }
        }
        async fn try_acquire(&self) -> Option<Role> {
            Some(self.current_role())
        }
    }
    set_lease_gate(holder.map(|(id, label)| Arc::new(Standby(id.to_owned(), label.to_owned())) as Arc<dyn LeaseGate>));
}

/// Hook observations a standby could not apply (they belong to the holder's hub).
static OBSERVE_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many local pane observations this standby dropped instead of writing its own hub DB.
pub fn observe_dropped() -> u64 {
    OBSERVE_DROPPED.load(std::sync::atomic::Ordering::Relaxed)
}

/// True when this daemon is on standby: the observation goes to the paired holder (which
/// supervises this machine's panes) instead of a hub database nobody reads; an unknown or
/// unpaired holder drops it with a warning and the `observe_dropped` counter.
fn drop_observation_on_standby(what: &str, observation: impl FnOnce() -> Value) -> bool {
    let Some((holder_machine_id, holder_label)) = standby_holder() else {
        return false;
    };
    let holder = holder_link::Holder { machine_id: holder_machine_id, label: holder_label };
    if holder.machine_id.is_none() && holder.label.is_none() {
        if holder_paired() {
            note_dropped(what, &holder);
        }
        return true;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        if holder_paired() {
            note_dropped(what, &holder);
        }
        return true;
    };
    let observation = observation();
    let what = what.to_owned();
    runtime.spawn(async move {
        let hosts = holder_link::DaemonPairedHosts(DaemonClient::new());
        let sent = holder_link::LINK
            .forward(&holder, &hosts, &holder_link::AccountService, holder_observe(observation))
            .await;
        match sent {
            Ok(_) => OBSERVE_DROPPED.store(0, std::sync::atomic::Ordering::Relaxed),
            Err(failure) => {
                tracing::debug!(code = %failure.code, "observation not forwarded");
                if holder_paired() {
                    note_dropped(&what, &holder);
                }
            }
        }
    });
    true
}

/// An observation this standby could not hand to the holder: counted and logged.
fn note_dropped(what: &str, holder: &holder_link::Holder) {
    OBSERVE_DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tracing::warn!(what, holder = ?holder.label.as_ref().or(holder.machine_id.as_ref()), "standby dropped a supervisor observation");
}

fn holder_observe(observation: Value) -> crate::paired_host::client::Operation {
    crate::paired_host::client::Operation::SupervisorObserve { observation }
}

/// Whether this machine holds a usable agent-control grant on the supervisor holder (the
/// snapshot's `hub.holderPaired`, read by status).
pub fn holder_paired() -> bool {
    holder_link::LINK.holder_paired()
}

/// `"paired"`, `"not paired to holder"` or `"no holder"`.
pub fn holder_pairing_state() -> &'static str {
    holder_link::LINK.pairing_state()
}

/// Why this machine is not paired to the holder when the owner can fix it: no account session.
pub fn holder_pairing_reason() -> Option<&'static str> {
    holder_link::LINK.pairing_reason()
}

/// The holder, when this daemon is on standby.
fn current_holder() -> Option<holder_link::Holder> {
    standby_holder().map(|(machine_id, label)| holder_link::Holder { machine_id, label })
}

/// The holder applies a standby's observation of its own panes as if local, with `host_id`
/// the sender machine's paired host key on this holder (the key its remote panes are bound
/// under): a keystroke burst, a relayed input, or a worker report. `machine_id` is the sending
/// device's machine; a machine this holder has not paired supervises nothing here.
pub async fn apply_observation(
    machine_id: Option<&str>,
    hosts: &[crate::paired_host::inventory::HostView],
    observation: Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::RequestFailure;
    if let Some(refusal) = standby_refusal() {
        return Err(refusal);
    }
    ensure_open().await;
    let Some((hub, _)) = supervisor_view() else {
        return Err(RequestFailure::new("SUPERVISOR_UNAVAILABLE", "the supervisor hub is not open in this daemon"));
    };
    let Some(machine_id) = machine_id else {
        return Err(RequestFailure::new("FORBIDDEN", "the observing device names no machine"));
    };
    let Some(host_id) = observer_host(hosts, machine_id) else {
        return Err(RequestFailure::new(
            "NOT_FOUND",
            format!("machine {machine_id} is not a paired host of the supervisor holder"),
        ));
    };
    apply_observation_to(&hub.pool, &host_id, observation).await
}

/// The paired host key this holder binds `machine_id`'s panes under
/// (`<origin>/host/<machine>`), when it paired that machine.
fn observer_host(hosts: &[crate::paired_host::inventory::HostView], machine_id: &str) -> Option<String> {
    hosts.iter().find(|host| host.machine_id == machine_id).map(|host| host.host_id.clone())
}

async fn apply_observation_to(
    pool: &ferryx_hub::goals::SqlitePool,
    host_id: &str,
    observation: Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::RequestFailure;
    let invalid = |what: &str| RequestFailure::new("INVALID_REQUEST", format!("observation: {what}"));
    let text = |key: &str| observation[key].as_str().map(str::to_owned).ok_or_else(|| invalid(key));
    let storage = |error: HubError| RequestFailure::new("STORAGE", error.to_string());
    match observation["kind"].as_str() {
        Some("keystrokes") => {
            let now_ms = observation["nowMs"].as_u64().ok_or_else(|| invalid("nowMs"))?;
            let recorded = record_forwarded_keystrokes(pool, &KEYSTROKE_BURSTS, host_id, &text("sessionId")?, now_ms)
                .await
                .map_err(storage)?;
            Ok(json!({ "ok": true, "recorded": recorded, "hostId": host_id }))
        }
        Some("agentControlInput") => {
            let op: AgentControlOp =
                serde_json::from_value(observation["op"].clone()).map_err(|_| invalid("op"))?;
            let recorded = record_forwarded_control_turn(pool, host_id, &op).await.map_err(storage)?;
            Ok(json!({ "ok": true, "recorded": recorded, "hostId": host_id }))
        }
        Some("workerReport") => {
            match ferryx_hub::lanes::dispatch::report_from_worker(
                pool,
                &generation_runtime(),
                host_id,
                &text("sessionId")?,
                &text("eventId")?,
                &text("body")?,
            )
            .await
            {
                Ok(report) => {
                    let mut value = json!(report);
                    value["ok"] = json!(true);
                    Ok(value)
                }
                Err(error) => Err(RequestFailure::new(error.code(), error.to_string())),
            }
        }
        _ => Err(invalid("kind")),
    }
}

fn standby_error(role: &crate::daemon::supervisor_lease_role::Role) -> HubStartError {
    use crate::daemon::supervisor_lease_role::Role;
    match role {
        Role::Standby { holder_machine_id, holder_label, .. } => HubStartError::Standby {
            holder_machine_id: holder_machine_id.clone(),
            holder_label: holder_label.clone(),
        },
        _ => HubStartError::Standby { holder_machine_id: None, holder_label: None },
    }
}

/// The control.sock answer to a start refused on standby: `{"status":"standby","holder":...}`.
/// `holder` is the holder's label (its machine id when it has none, null when unknown).
#[cfg(any(unix, test))]
fn standby_reply(error: &HubStartError) -> Value {
    let holder = match error {
        HubStartError::Standby { holder_machine_id, holder_label } => {
            holder_label.clone().or_else(|| holder_machine_id.clone())
        }
        _ => None,
    };
    json!({ "status": "standby", "op": "start", "holder": holder })
}

/// Clears the persisted stop and runs `spawn` into the empty slot, but only on the lease holder:
/// a standby first asks for the lease (never forced) and is refused with the holder when the
/// relay says no, before anything is written.
async fn gated_start<F, Fut>(
    running: &tokio::sync::Mutex<Option<Generation>>,
    pool: &ferryx_hub::goals::SqlitePool,
    lease: Option<&dyn LeaseGate>,
    spawn: F,
) -> Result<bool, HubStartError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Generation>,
{
    if HUB_TASKS.is_retired() {
        return Err(HubStartError::HandedOver);
    }
    if let Some(lease) = lease {
        if !lease.allows_hub() {
            let role = lease.try_acquire().await.unwrap_or_else(|| lease.current_role());
            if !lease.allows_hub() {
                return Err(standby_error(&role));
            }
        }
    }
    if let Err(error) = ferryx_hub::control::clear_stopped(pool).await {
        tracing::warn!(%error, "hub start did not clear the stopped flag");
        return Err(HubStartError::Storage(error.to_string()));
    }
    crate::supervisor_checkpoint::shared().set_hub_stopped(false);
    let mut slot = running.lock().await;
    if slot.is_some() {
        return Ok(false);
    }
    *slot = Some(spawn().await);
    Ok(true)
}

/// The side effects of opening a generation, behind a seam tests count.
#[async_trait]
trait GenerationEffects: Send + Sync {
    /// Refreshes the owner-directive projection before anything is delivered.
    async fn refresh_directives(&self, _launch: &HubLaunch) {}
    /// Posts the stored chat replies (Slack, Discord).
    async fn flush_pending(&self, pool: &ferryx_hub::goals::SqlitePool);
    /// Launches the supervisor pane.
    async fn launch_pane(&self, launch: &HubLaunch, cwd: &str, command: &[String]);
    /// Starts the generation's tasks.
    async fn spawn(&self, launch: &HubLaunch) -> Generation;
}

/// The daemon's real effects.
struct DaemonEffects;

#[async_trait]
impl GenerationEffects for DaemonEffects {
    async fn refresh_directives(&self, launch: &HubLaunch) {
        // The owner-directive projection is refreshed when this machine opens a holder
        // generation, never on a standby's daemon start. It runs before the boot flush so stored
        // replies are checked against the directives.
        if let Err(error) = ferryx_hub::owner_directives::current(&launch.hub.pool).await {
            tracing::warn!(%error, "owner directives were not initialized");
        }
    }

    async fn flush_pending(&self, pool: &ferryx_hub::goals::SqlitePool) {
        if let Err(error) = ferryx_hub::chat::reply::flush_pending(pool).await {
            tracing::warn!(%error, "stored chat replies were not flushed");
        }
    }

    async fn launch_pane(&self, launch: &HubLaunch, cwd: &str, command: &[String]) {
        if let Err(error) = launch.bridge.launch_pane(cwd, command).await {
            tracing::warn!(%error, "supervisor pane was not launched");
        }
    }

    async fn spawn(&self, launch: &HubLaunch) -> Generation {
        spawn_generation(launch).await
    }
}

/// The side effects of a running hub that must never run on a standby: owner directives are
/// refreshed, stored chat replies are posted and the supervisor pane is launched, then the
/// generation's tasks start.
async fn open_generation(launch: &HubLaunch) -> Generation {
    launch.effects.refresh_directives(launch).await;
    launch.effects.flush_pending(&launch.hub.pool).await;
    if launch.config.supervisor_pane {
        let preset = ferryx_hub::meta::pane::SupervisorPanePreset::from_parts(
            launch.config.supervisor_cwd.clone().unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
            Vec::new(),
        );
        tracing::info!(title = %preset.title, "supervisor pane preset is armed");
        if !preset.command.is_empty() {
            launch.effects.launch_pane(launch, &preset.cwd.to_string_lossy(), &preset.command).await;
        }
    }
    let generation = launch.effects.spawn(launch).await;
    // A start or promotion puts it in the slot while holding the slot lock, so a woken reader
    // of the slot sees it.
    PANEL_CONSUMERS_CHANGED.notify_waiters();
    generation
}

/// The generation a booting hub runs: none while the owner stopped it, none on a standby.
async fn boot_generation(launch: &HubLaunch, stopped: bool, lease: Option<&dyn LeaseGate>) -> Option<Generation> {
    let standby = lease.is_some_and(|lease| !lease.allows_hub());
    if stopped || standby {
        return None;
    }
    Some(open_generation(launch).await)
}

/// The boot of [`start_opened`]: the boot generation (if any) goes into the running slot,
/// which is published with the hub for the view, the phone and control.sock.
async fn boot_hub(
    launch: &HubLaunch,
    stopped: bool,
    lease: Option<&dyn LeaseGate>,
) -> Arc<tokio::sync::Mutex<Option<Generation>>> {
    let generation = boot_generation(launch, stopped, lease).await;
    let running = Arc::new(tokio::sync::Mutex::new(generation));
    publish_hub(launch, &running);
    PANEL_CONSUMERS_CHANGED.notify_waiters();
    running
}

/// Lease loss: aborts the running generation and waits for its tasks. Unlike `hub stop` it
/// never writes hub_stopped, which stays the owner's choice. Returns whether one ran.
async fn stand_down(running: &tokio::sync::Mutex<Option<Generation>>) -> bool {
    let Some(generation) = running.lock().await.take() else {
        return false;
    };
    generation.end().await;
    true
}

/// Follows the lease client's start/stop decisions: `false` stands the generation down,
/// `true` (promotion) runs `promote` into the empty slot.
async fn follow_lease<F, Fut>(
    mut wanted: tokio::sync::watch::Receiver<bool>,
    running: Arc<tokio::sync::Mutex<Option<Generation>>>,
    mut promote: F,
) where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Option<Generation>> + Send,
{
    while wanted.changed().await.is_ok() {
        let run = *wanted.borrow_and_update();
        if run {
            let mut slot = running.lock().await;
            if slot.is_none() {
                *slot = promote().await;
                if slot.is_some() {
                    tracing::info!("supervisor lease held; hub generation started");
                }
            }
        } else if stand_down(&running).await {
            tracing::info!("supervisor lease lost; hub generation stopped, hub_stopped unchanged");
        }
    }
}

/// `hub.sqlite.incoming` next to `database`: what a checkpoint import staged.
fn staged_database(database: &std::path::Path) -> Option<std::path::PathBuf> {
    database
        .parent()
        .map(|dir| dir.join(ferryx_hub::checkpoint_import::INCOMING_DB))
}

/// Folds the staged database's WAL into its main file and switches it to a rollback journal,
/// so the one file the staged swap moves into place carries every committed row (a `-wal`
/// beside `.incoming` would not follow the rename).
async fn seal_staged_database(incoming: std::path::PathBuf) -> Result<(), HubError> {
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = rusqlite::Connection::open(&incoming).map_err(|error| error.to_string())?;
        conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT).map_err(|error| error.to_string())?;
        let busy: i64 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if busy != 0 {
            return Err("its WAL is still in use".into());
        }
        let mode: String = conn
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(format!("journal mode stayed {mode}"));
        }
        conn.close().map_err(|(_, error)| error.to_string())
    })
    .await
    .map_err(|error| HubError::message(format!("staged hub database: {error}")))?
    .map_err(|error| HubError::message(format!("staged hub database was not sealed: {error}")))
}

/// Seals a database a checkpoint import staged next to `database` and closes `pool`, so the
/// next hub open swaps it in through the import's own swap (under the open lock; the old file
/// and its `-wal`/`-shm` are kept as `hub.sqlite.pre-move-<ts>`, a failed swap is rolled back).
/// Returns whether one was staged. Only called while no generation runs, so nothing else
/// writes the closed pool.
async fn close_for_staged_swap(
    pool: &ferryx_hub::goals::SqlitePool,
    database: &std::path::Path,
) -> Result<bool, HubError> {
    let Some(incoming) = staged_database(database) else {
        return Ok(false);
    };
    if !tokio::fs::try_exists(&incoming).await.unwrap_or(false) {
        return Ok(false);
    }
    seal_staged_database(incoming.clone()).await?;
    // Nothing may keep using the stores of the pool about to close.
    panel_autonomy::uninstall();
    // Resolves once every connection of the old pool is closed, so the swap can rename the file.
    ferryx_hub::storage::close_fully(pool).await;
    Ok(true)
}

/// Promotion (Standby -> Holder): reopens the hub on a staged database first, then runs a
/// generation when the owner has not stopped the hub (or FERRYX_HUB=on).
async fn promote_generation() -> Option<Generation> {
    let (_, running) = supervisor_view()?;
    let mut launch = supervisor_launch()?;
    let database = launch
        .config
        .database_path
        .clone()
        .unwrap_or_else(ferryx_hub::hub::default_database_path);
    // A takeover granted against a pulled checkpoint stages it first (todo 7's import).
    if let Some(dir) = database.parent() {
        crate::supervisor_move::import_pending(dir).await;
    }
    match close_for_staged_swap(&launch.hub.pool, &database).await {
        Ok(false) => {}
        // Hub::open applies the staged swap before its pool exists.
        Ok(true) => match Hub::open(launch.config.clone(), launch.bridge.clone()).await {
            Ok(hub) => {
                if let Err(error) = ferryx_hub::lanes::kibitzer::ensure_schema(&hub.pool).await {
                    tracing::warn!(%error, "kibitzer schema was not created");
                }
                launch.hub = hub;
                publish_hub(&launch, &running);
                panel_autonomy::install(&launch).await;
                tracing::info!(path = %database.display(), "hub reopened on the staged database");
            }
            Err(error) => {
                tracing::warn!(%error, "hub did not reopen on the staged database");
                return None;
            }
        },
        Err(error) => {
            tracing::warn!(%error, "staged hub database was not swapped in");
            return None;
        }
    }
    let forced_on = std::env::var("FERRYX_HUB").ok().as_deref() == Some("on");
    if !forced_on && ferryx_hub::control::is_stopped(&launch.hub.pool).await.unwrap_or(true) {
        tracing::info!("supervisor lease held; hub stays stopped until hub start");
        return None;
    }
    Some(open_generation(&launch).await)
}

/// The lease client's [`crate::daemon::supervisor_lease_client::HubSwitch`]: its start/stop decisions, followed by [`follow_lease`].
struct HubLeaseSwitch {
    wanted: Arc<tokio::sync::watch::Sender<bool>>,
}

impl crate::daemon::supervisor_lease_client::HubSwitch for HubLeaseSwitch {
    fn start_hub(&self) {
        self.wanted.send_replace(true);
    }

    fn stop_hub(&self, reason: crate::daemon::supervisor_lease_role::StandDownReason) {
        tracing::info!(?reason, "supervisor lease stand-down");
        self.wanted.send_replace(false);
    }
}

/// Starts the lease client over `relay`'s control channel; the caller tracks its task.
async fn spawn_lease_client(
    relay: crate::remote::relay_client::RelayClient,
    wanted: tokio::sync::watch::Sender<bool>,
    handover_manager: Arc<crate::daemon::handover::HandoverManager>,
    carried: Option<crate::daemon::supervisor_lease_client::LiveGrant>,
) -> (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>) {
    use crate::daemon::supervisor_lease_client::spawn_supervisor_lease_client;
    let enrollment = crate::ipc::run_blocking(|| Ok(crate::account::enroll_client::load_enrollment_record()))
        .await
        .ok()
        .flatten();
    let account = enrollment.map(|record| record.account_id);
    let machine_id = lease_machine_id().await;
    // A handover successor renews the lease its predecessor handed over at commit (same
    // machine id and fence) instead of acquiring a new one; a rebind finds it already taken.
    let own_machine_id = machine_id.clone();
    let config = lease_client_config(machine_id, account, &handover_manager);
    // One Arc for the switch and the stop signal: `stand_down_now` sends on the watch the
    // switch drives (clones of a watch sender share its channel, so `follow_relay`'s too).
    let wanted = Arc::new(wanted);
    install_lease_stop(Some(Arc::clone(&wanted)));
    // A rebind to a replaced relay resumes the grant the replaced client still held.
    let config = crate::daemon::supervisor_lease_client::LeaseClientConfig { resumed: carried, ..config };
    let (handle, task) =
        spawn_supervisor_lease_client(config, Arc::new(relay), Arc::new(HubLeaseSwitch { wanted })).await;
    // A later handover commit freezes this client and hands its lease to the successor.
    let handover: Arc<dyn crate::daemon::handover::SupervisorLeaseHandover> = Arc::new(handle.state().clone());
    handover_manager.set_supervisor_lease(Some(handover));
    // Supervisor inputs are stamped with this lease's fence, checked right before each send;
    // a rebound client replaces the previous client's source.
    let source: Arc<dyn crate::agent_control::fence::SupervisorFenceSource> = Arc::new(handle.state().clone());
    crate::agent_control::fence::install_source(Some(source));
    // A move drives this client; a rebound client replaces the previous client's handle.
    *LEASE_HANDLE.write().unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
    LEASE_INSTALLED.notify_waiters();
    let roles = handle.subscribe();
    let handle_roles = handle.subscribe();
    let gate: Arc<dyn LeaseGate> = Arc::new(handle);
    // The hub crate's holder predicate (chat sends, goal settles) follows this client; a
    // rebound client replaces the previous client's gate.
    install_holder_gate(Some(Arc::clone(&gate)));
    let pairing = tokio::spawn(follow_holder_pairing(handle_roles, own_machine_id.clone()));
    BOOT_TASKS.track(&pairing);
    let archiving = tokio::spawn(archive_on_first_standby(roles, own_machine_id));
    BOOT_TASKS.track(&archiving);
    (gate, task)
}

/// The holder another machine is for `role`, as the holder link knows it; `None` when this
/// machine holds (or may hold) the lease or the holder's machine is unknown.
fn holder_of_role(role: &crate::daemon::supervisor_lease_role::Role, own_machine_id: &str) -> Option<holder_link::Holder> {
    match role {
        crate::daemon::supervisor_lease_role::Role::Standby { holder_machine_id: Some(id), holder_label, .. }
            if id != own_machine_id =>
        {
            Some(holder_link::Holder { machine_id: Some(id.clone()), label: holder_label.clone() })
        }
        _ => None,
    }
}

/// Keeps the holder link's pairing state on the role: status reads "not paired to holder"
/// (then "paired" once a pairing attempt succeeds) while a holder is known, "no holder"
/// otherwise. A newly named holder machine (a first standby, a later B -> C move) is paired to
/// at once ([`crate::supervisor_move::pair_to_holder`]) instead of on the next periodic pull.
async fn follow_holder_pairing(
    roles: tokio::sync::watch::Receiver<crate::daemon::supervisor_lease_role::Role>,
    own_machine_id: String,
) {
    follow_holder_pairing_with(roles, own_machine_id, &holder_link::LINK, crate::supervisor_move::pair_to_holder).await;
}

/// [`follow_holder_pairing`] on `link`, pairing through `pair` once per newly named holder
/// machine; a role naming the same holder again does not pair again.
async fn follow_holder_pairing_with<P, PF>(
    mut roles: tokio::sync::watch::Receiver<crate::daemon::supervisor_lease_role::Role>,
    own_machine_id: String,
    link: &holder_link::HolderLink,
    mut pair: P,
) where
    P: FnMut(holder_link::Holder) -> PF,
    PF: std::future::Future<Output = ()>,
{
    let mut followed: Option<String> = None;
    loop {
        let holder = holder_of_role(&roles.borrow_and_update(), &own_machine_id);
        link.note_holder(holder.as_ref());
        let named = holder.as_ref().and_then(|holder| holder.machine_id.clone());
        if named != followed {
            followed = named;
            if let Some(holder) = holder {
                pair(holder).await;
            }
        }
        if roles.changed().await.is_err() {
            return;
        }
    }
}

/// The hub directory: the directory of the hub database this daemon opens (the open hub's,
/// else the configured one before it opened).
fn daemon_hub_dir() -> std::path::PathBuf {
    let database = match supervisor_launch() {
        Some(launch) => launch.config.database_path.clone(),
        None => HubConfig::load().ok().and_then(|config| config.database_path),
    }
    .unwrap_or_else(ferryx_hub::hub::default_database_path);
    database.parent().map(std::path::Path::to_path_buf).unwrap_or_default()
}

/// First-rollout adoption (plan todo 13): the first time this daemon learns another machine
/// holds the supervisor lease, it pulls the holder's checkpoint right away
/// ([`crate::supervisor_move::pull_from_holder`], which also pairs this machine to the
/// holder), learns the holder's supervisor id from that checkpoint and archives this hub only
/// when its identity differs ([`archive_for_holder`]). Until a pulled holder checkpoint names
/// the holder's supervisor id the pull is retried (a stored checkpoint without an identity,
/// such as a young holder's first one before its supervisor was set up, does not end it),
/// first after [`FIRST_PUBLISH_RETRY`] (a young holder publishes its first checkpoint within
/// that), then backing off to [`crate::supervisor_checkpoint::PUBLISH_EVERY`]; the
/// publisher's periodic pull takes over once the identity is known.
async fn archive_on_first_standby(
    roles: tokio::sync::watch::Receiver<crate::daemon::supervisor_lease_role::Role>,
    own_machine_id: String,
) {
    pull_until_holder_checkpoint(
        roles,
        own_machine_id,
        FIRST_PUBLISH_RETRY,
        crate::supervisor_checkpoint::PUBLISH_EVERY,
        crate::supervisor_move::pull_from_holder,
        crate::supervisor_move::known_holder_supervisor_id,
    )
    .await;
}

/// While this machine is standby under another holder, runs `pull` until `known` names the
/// holder's supervisor id, then returns; a stored checkpoint that names no identity does not
/// end the loop. Between pulls it waits `first`, doubling up to `cap`, or for a role change; a
/// newly named holder starts again from `first`. A role that is not standby under another
/// holder pulls nothing and waits for the next role change. Returns when the role stream ends.
async fn pull_until_holder_checkpoint<P, PF, K, KF>(
    mut roles: tokio::sync::watch::Receiver<crate::daemon::supervisor_lease_role::Role>,
    own_machine_id: String,
    first: std::time::Duration,
    cap: std::time::Duration,
    mut pull: P,
    mut known: K,
) where
    P: FnMut() -> PF,
    PF: std::future::Future,
    K: FnMut() -> KF,
    KF: std::future::Future<Output = Option<String>>,
{
    use crate::daemon::supervisor_lease_role::Role;
    let mut followed: Option<String> = None;
    let mut wait = first;
    loop {
        let holder = match &*roles.borrow_and_update() {
            Role::Standby { holder_machine_id: Some(holder), .. } if *holder != own_machine_id => Some(holder.clone()),
            _ => None,
        };
        let Some(holder) = holder else {
            if roles.changed().await.is_err() {
                return;
            }
            continue;
        };
        if followed.as_deref() != Some(holder.as_str()) {
            followed = Some(holder);
            wait = first;
        }
        pull().await;
        if known().await.is_some() {
            return;
        }
        tokio::select! {
            changed = roles.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep(wait) => wait = (wait * 2).min(cap),
        }
    }
}

/// Standby for a holder whose supervisor id is `holder_supervisor_id` (read from its
/// checkpoint): archives this hub once when it holds another supervisor identity, so its open
/// goals become adoptable into the holder by an owner action. A hub of the holder's own
/// identity (a former holder that moved away) is left alone.
pub(crate) async fn archive_for_holder(holder_supervisor_id: &str) {
    let dir = daemon_hub_dir();
    match ferryx_hub::adoption::archive_for_holder(&dir, Some(holder_supervisor_id), unix_now() as i64).await {
        Ok(Some(archive)) => {
            tracing::info!(archive = %archive.display(), "standby for a holder of another supervisor identity: hub database archived; its open goals are adoptable");
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "the hub database was not archived on standby"),
    }
}

/// The holder's supervisor id: the open hub's own identity while this machine holds the
/// lease, else the one the holder's last pulled checkpoint names; `None` when not known.
async fn holder_supervisor_id() -> Option<String> {
    if lease_handle().is_some_and(|handle| handle.is_holder_now()) {
        let launch = supervisor_launch()?;
        return ferryx_hub::supervisor::identities(&launch.hub.pool)
            .await
            .ok()?
            .into_iter()
            .next()
            .map(|identity| identity.supervisor_id);
    }
    crate::supervisor_move::known_holder_supervisor_id().await
}

/// Open goals of this machine's archived hub not yet adopted into the holder, for the status
/// snapshot's `adoptable` field and the standby UI ("Adoptable from <fromMachine>"). Empty
/// when this hub was never archived; a read failure is logged and reported as empty.
pub async fn adoptable_goals() -> Vec<ferryx_hub::adoption::AdoptableGoal> {
    let from = lease_machine_id().await;
    let holder = holder_supervisor_id().await;
    match ferryx_hub::adoption::adoptable_goals(&daemon_hub_dir(), &from, holder.as_deref()).await {
        Ok(goals) => goals,
        Err(error) => {
            tracing::warn!(%error, "adoptable archived goals could not be read");
            Vec::new()
        }
    }
}

/// The phone's Adopt action, served inside the daemon (`POST /api/v1/supervisor/adopt-archived`):
/// [`adopt_archived`] whose send step never opens a daemon-socket connection. That
/// connection would come from the daemon itself, which on Windows is only
/// `TokenAuthenticated` and so may not mutate the supervisor (`supervisor_peer::refusal`).
/// On standby each goal goes to the holder over the paired channel from the installed
/// inventory; on the holder it is served by [`supervisor_request`] as the phone `device_id`.
pub async fn adopt_archived_in_process(
    state: &RemoteGatewayState,
    device_id: &str,
    goal_id: Option<String>,
) -> Result<Vec<ferryx_hub::adoption::AdoptReport>, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::adoption::AdoptSelection;
    use ferryx_hub::supervisor::request::RequestFailure;
    let selection = goal_id.map_or(AdoptSelection::All, AdoptSelection::Goal);
    let caller = SupervisorCaller::Remote { device_id: device_id.to_owned() };
    let caller = &caller;
    ferryx_hub::adoption::adopt_archived(&adopt_hub_dir(state), &selection, move |envelope| {
        adopt_send(state, caller, envelope)
    })
    .await
    .map_err(|error| RequestFailure::new(error.code(), error.to_string()))
}

/// The hub directory the phone's Adopt action reads its archive from.
fn adopt_hub_dir(state: &RemoteGatewayState) -> std::path::PathBuf {
    #[cfg(test)]
    if let Some(dir) = state.supervisor_test_hub_dir.read().clone() {
        return dir;
    }
    let _ = state;
    daemon_hub_dir()
}

/// One adopted goal's submit in process: to the holder over the paired channel on standby
/// (a standby whose inventory is not installed yet answers SUPERVISOR_STANDBY), else to this
/// hub's own request service.
async fn adopt_send(
    state: &RemoteGatewayState,
    caller: &SupervisorCaller,
    envelope: Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    if let Some(holder) = current_holder() {
        let Some(hosts) = crate::supervisor_move::installed_hosts() else {
            return Err(ferryx_hub::holder::standby_failure(holder.machine_id.as_deref(), holder.label.as_deref()));
        };
        return holder_link::LINK
            .forward(
                &holder,
                &holder_link::ServicePairedHosts(hosts),
                &holder_link::AccountService,
                crate::paired_host::client::Operation::SupervisorRequest { envelope },
            )
            .await;
    }
    supervisor_request(state, caller.clone(), envelope).await
}

/// The owner's Adopt action (`ferryx hub adopt-archived`, the desktop button): sends the
/// selected archived goals to the holder through this daemon's `SupervisorRequestV1`
/// (a standby forwards it to the holder over the paired channel) and records each adopted one
/// in `adopted-goals.json`. `goal_id` `None` adopts every goal not adopted yet. The phone's
/// route runs inside the daemon and uses [`adopt_archived_in_process`] instead.
pub async fn adopt_archived(
    goal_id: Option<String>,
) -> Result<Vec<ferryx_hub::adoption::AdoptReport>, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::adoption::AdoptSelection;
    use ferryx_hub::supervisor::request::RequestFailure;
    let selection = goal_id.map_or(AdoptSelection::All, AdoptSelection::Goal);
    ferryx_hub::adoption::adopt_archived(&daemon_hub_dir(), &selection, |envelope| {
        forward_to_daemon(envelope, false)
    })
    .await
    .map_err(|error| RequestFailure::new(error.code(), error.to_string()))
}

/// `ferryx hub adopt-archived [--goal <id> | --all]`.
fn hub_adopt_archived_cli(args: &[String]) -> i32 {
    let goal_id = match args {
        [] => None,
        [flag] if flag == "--all" => None,
        [flag, goal] if flag == "--goal" => Some(goal.clone()),
        _ => {
            eprintln!("usage: ferryx hub adopt-archived [--goal <id> | --all]");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        match adopt_archived(goal_id).await {
            Ok(reports) => {
                let failed = reports.iter().any(|report| !report.adopted);
                println!("{}", json!({ "adopted": reports }));
                i32::from(failed)
            }
            Err(failure) => {
                eprintln!("{}", failure.to_json());
                1
            }
        }
    })
}

/// Bumped each time a relay client is published (the gateway's start, `replace_relay`).
static RELAY_PUBLISHED: std::sync::LazyLock<tokio::sync::watch::Sender<u64>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// Called by the gateway right after it published a relay client in `relay_client`.
pub(crate) fn note_relay_published() {
    RELAY_PUBLISHED.send_modify(|published| *published += 1);
}

/// Binds the lease client to every relay client published after the hub started, so the hub
/// is never unleased once a relay exists: a first relay starts the client, a replaced relay
/// rebinds it (the previous client is aborted). A client that binds on standby stands the
/// running generation down through `wanted`.
async fn follow_relay<C, R, B, Fut>(
    mut published: tokio::sync::watch::Receiver<u64>,
    mut relay: R,
    mut bind: B,
    mut bound: Option<(Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)>,
    wanted: tokio::sync::watch::Sender<bool>,
) where
    C: Send,
    R: FnMut() -> Option<C> + Send + 'static,
    B: FnMut(C, Option<crate::daemon::supervisor_lease_client::LiveGrant>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)> + Send,
{
    while published.changed().await.is_ok() {
        let Some(client) = relay() else { continue };
        // The grant the replaced client holds now carries into the rebound one, so a relay
        // replacement never stands the holder's generation down.
        let carried = bound.as_ref().and_then(|(gate, _)| gate.live_grant());
        if let Some((_, previous)) = bound.take() {
            previous.abort();
        }
        let (gate, task) = bind(client, carried).await;
        let standby = !gate.allows_hub();
        set_lease_gate(Some(Arc::clone(&gate)));
        bound = Some((gate, task));
        if standby {
            wanted.send_replace(false);
        }
        tracing::info!(standby, carried = carried.is_some(), "supervisor lease client bound to the published relay");
    }
}

/// Production lease client settings. A handover successor renews the lease its predecessor
/// handed over at commit (same machine id and fence) instead of acquiring a new one.
fn lease_client_config(
    machine_id: String,
    account: Option<String>,
    handover_manager: &crate::daemon::handover::HandoverManager,
) -> crate::daemon::supervisor_lease_client::LeaseClientConfig {
    let mut config = crate::daemon::supervisor_lease_client::LeaseClientConfig::system(machine_id, account);
    config.handed_over = handover_manager.take_handed_supervisor_lease();
    config
}

/// The lease client handle a move drives, installed with the lease gate.
static LEASE_HANDLE: std::sync::RwLock<Option<crate::daemon::supervisor_lease_client::SupervisorLeaseHandle>> =
    std::sync::RwLock::new(None);

/// Wakes the checkpoint publisher when a lease client is installed.
static LEASE_INSTALLED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(crate) fn lease_handle() -> Option<crate::daemon::supervisor_lease_client::SupervisorLeaseHandle> {
    LEASE_HANDLE.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The hub directory of the open hub (where `hub.sqlite` lives); `None` before it opened.
pub(crate) fn open_hub_dir() -> Option<std::path::PathBuf> {
    supervisor_launch().map(|launch| hub_dir(&launch))
}

fn hub_dir(launch: &HubLaunch) -> std::path::PathBuf {
    let database = launch.config.database_path.clone().unwrap_or_else(ferryx_hub::hub::default_database_path);
    database.parent().map(std::path::Path::to_path_buf).unwrap_or_default()
}

/// Exports the running hub as this holder's newest checkpoint and records it for the next
/// renew (and the release). Returns its id.
async fn publish_checkpoint(launch: &HubLaunch) -> Result<String, String> {
    publish_checkpoint_naming(launch).await.map(|(id, _)| id)
}

/// [`publish_checkpoint`], also telling whether the published checkpoint's manifest names a
/// supervisor identity (false while the hub has no `supervisor_identity` row yet).
async fn publish_checkpoint_naming(launch: &HubLaunch) -> Result<(String, bool), String> {
    use crate::supervisor_checkpoint as cp;
    let dir = cp::checkpoint_dir().ok_or("the Ferryx data directory cannot be resolved")?;
    let machine_id = lease_machine_id().await;
    let tmp = dir.join(format!(".export-{}.partial", uuid::Uuid::new_v4().simple()));
    tokio::fs::create_dir_all(&dir).await.map_err(|error| error.to_string())?;
    let mut request = ferryx_hub::checkpoint::ExportRequest::new(
        hub_dir(launch),
        machine_id,
        tmp.clone(),
        ferryx_hub::checkpoint_import::default_private_writer(),
    );
    request.env_file = ferryx_hub::hub_env::env_file_path();
    request.memory_root =
        ferryx_hub::hub_env::home_dir().map(|home| home.join(".omo").join("memory").join("agents"));
    // The archive records the provider whose conversation this hub's filesystem belongs to, so a
    // restore on another machine can refuse when that provider cannot rewind (T4's gate). This
    // is the production writer for `CheckpointManifest::provider`; without it every real archive
    // carried `null` and the gate only ever fired on a hand-edited archive.
    request.provider = cp::supervisor_conversation_provider();
    let exported = ferryx_hub::checkpoint::export(&launch.hub.pool, &request).await;
    let result = match exported {
        Ok(exported) => {
            let store = cp::CheckpointStore::new(dir);
            let id = exported.checkpoint_id.clone();
            let named = exported.manifest.supervisor_id.is_some();
            let saved = tokio::task::spawn_blocking(move || {
                let bytes = std::fs::read(&exported.path)?;
                store.save(&exported.checkpoint_id, &bytes, unix_now(), false)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|saved| saved.map_err(|error| error.to_string()));
            saved.map(|entry| {
                cp::shared().publish(entry);
                (id, named)
            })
        }
        Err(error) => Err(error.to_string()),
    };
    let _ = tokio::fs::remove_file(&tmp).await;
    result
}

/// This machine's lease id: the machine id the relay authenticates its control socket by and
/// records as `holder_machine_id` / `reserved_for` (the account's `machines.machine_id`, the
/// one paired hosts know it by), not the enrollment's `machine_record_id`, which the relay
/// never sees. `local` without an enrollment.
pub(crate) async fn lease_machine_id() -> String {
    crate::ipc::run_blocking(|| {
        if crate::account::enroll_client::load_enrollment_record().is_none() {
            return Ok(None);
        }
        Ok(crate::remote::auth::canonical_identity_dir()
            .ok()
            .and_then(|dir| crate::remote::auth::load_or_generate_machine_identity(&dir).ok())
            .map(|identity| identity.machine_id))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_else(|| "local".to_owned())
}

/// The holder side of a move (`POST /api/v1/supervisor/release-to`): quiesces the generation,
/// publishes the final checkpoint and releases the lease reserved for `target`. Only a
/// `Released` ack from the relay hands the supervisor away; a failed export or a refused /
/// unanswered release restarts the generation, and the lease client keeps holding (role,
/// renewals and auto-acquire untouched). Returns the final checkpoint id.
pub async fn release_supervisor_to(target: &str) -> Result<Option<String>, crate::supervisor_checkpoint::MoveError> {
    ensure_open().await;
    use crate::supervisor_checkpoint::MoveError;
    let (Some(handle), Some(launch), Some((_, running))) = (lease_handle(), supervisor_launch(), supervisor_view()) else {
        return Err(MoveError::new(503, "SUPERVISOR_UNAVAILABLE", "the supervisor hub is not open in this daemon"));
    };
    if !handle.is_holder_now() {
        return Err(MoveError::new(409, crate::supervisor_checkpoint::SUPERVISOR_STANDBY, "this machine does not run the supervisor"));
    }
    let (handle, launch) = (&handle, &launch);
    let id = release_generation_to(
        &running,
        move || publish_checkpoint(launch),
        move || handle.release_to(target),
        move || async move {
            // Restore only while the lease still lets this machine run the hub. Only the tasks
            // restart: stored replies were flushed and the pane launched when it first ran.
            if handle.state().may_act_now() {
                Some(launch.effects.spawn(launch).await)
            } else {
                None
            }
        },
    )
    .await?;
    tracing::info!(target_machine = target, checkpoint = %id, "supervisor released to another machine");
    Ok(Some(id))
}

/// The order of a move's release: the generation is stood down so the final checkpoint holds
/// every write, the checkpoint is published, then the lease is released. A failed export or a
/// release the relay did not acknowledge as `Released` restarts the generation (`restart`, when
/// one ran) and returns the error, so the holder keeps running the supervisor.
async fn release_generation_to<P, PF, R, RF, S, SF>(
    running: &tokio::sync::Mutex<Option<Generation>>,
    publish: P,
    release: R,
    restart: S,
) -> Result<String, crate::supervisor_checkpoint::MoveError>
where
    P: FnOnce() -> PF,
    PF: std::future::Future<Output = Result<String, String>>,
    R: FnOnce() -> RF,
    RF: std::future::Future<Output = bool>,
    S: FnOnce() -> SF,
    SF: std::future::Future<Output = Option<Generation>>,
{
    use crate::supervisor_checkpoint::MoveError;
    let was_running = stand_down(running).await;
    let error = match publish().await {
        Ok(id) => {
            if release().await {
                return Ok(id);
            }
            MoveError::new(503, "SUPERVISOR_UNAVAILABLE", "the relay did not release the supervisor lease")
        }
        Err(error) => MoveError::new(500, "CHECKPOINT_EXPORT_FAILED", error),
    };
    if was_running {
        let mut slot = running.lock().await;
        if slot.is_none() {
            *slot = restart().await;
        }
        if slot.is_some() {
            tracing::info!(code = %error.code, "supervisor move failed; hub generation restarted");
        }
    }
    Err(error)
}

/// How soon a hold whose first checkpoint naming its supervisor identity is not published yet
/// first tries again.
const FIRST_PUBLISH_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a hold waits before its next first-publish attempt after `failed` attempts that
/// published no checkpoint naming a supervisor identity: [`FIRST_PUBLISH_RETRY`], doubling
/// with each further such attempt, up to `cap`.
fn first_publish_retry(failed: u32, cap: std::time::Duration) -> std::time::Duration {
    let factor = 1u32.checked_shl(failed.saturating_sub(1)).unwrap_or(u32::MAX);
    FIRST_PUBLISH_RETRY.saturating_mul(factor).min(cap)
}

/// Publishes a checkpoint of the running hub for the current hold. The hold's first publish is
/// done (`pending` false) once a published checkpoint names a supervisor identity; until then
/// `failed` counts the attempts that did not.
async fn publish_for_hold(launch: &HubLaunch, pending: &mut bool, failed: &mut u32) {
    match publish_checkpoint_naming(launch).await {
        Ok((_, true)) => {
            *pending = false;
            *failed = 0;
        }
        Ok((id, false)) => {
            if *pending {
                *failed = failed.saturating_add(1);
                tracing::info!(checkpoint = %id, "supervisor checkpoint names no supervisor identity yet; publishing again");
            }
        }
        Err(error) => {
            if *pending {
                *failed = failed.saturating_add(1);
            }
            tracing::warn!(%error, "supervisor checkpoint was not published");
        }
    }
}

/// Whether a hub generation runs now. Waits out a promotion holding the slot (it imports a
/// pulled checkpoint first), so a first export never races that import.
async fn generation_running() -> bool {
    match supervisor_view() {
        Some((_, running)) => running.lock().await.is_some(),
        None => false,
    }
}

/// Every [`crate::supervisor_checkpoint::PUBLISH_EVERY`] while this machine holds the lease:
/// a fresh checkpoint for the standbys, reported on the next renew. A leased hold also
/// publishes as soon as it starts, so a young holder's lease row carries a checkpoint, and
/// again ([`first_publish_retry`]) until one names its supervisor identity, so a standby can
/// learn it without waiting out the publish interval.
fn spawn_checkpoint_publisher() -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(crate::supervisor_checkpoint::PUBLISH_EVERY);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticks.tick().await;
        // True until the current leased hold published a checkpoint naming its identity.
        let mut hold_unpublished = true;
        // Publish attempts of this hold that named no identity (or failed) while it was true.
        let mut unnamed_publishes = 0u32;
        loop {
            // Armed before the handle is read, so a client installed from here on wakes the loop.
            let installed = LEASE_INSTALLED.notified();
            tokio::pin!(installed);
            installed.as_mut().enable();
            let handle = lease_handle();
            // Subscribed before the role is read, so a grant from here on wakes the loop.
            let mut roles = handle.as_ref().map(|handle| handle.subscribe());
            let leased_holder =
                handle.as_ref().is_some_and(|handle| handle.current_fence() > 0 && handle.is_holder_now());
            if !leased_holder {
                hold_unpublished = true;
                unnamed_publishes = 0;
            } else if hold_unpublished && generation_running().await {
                if let Some(launch) = supervisor_launch() {
                    publish_for_hold(&launch, &mut hold_unpublished, &mut unnamed_publishes).await;
                }
            }
            let role_changed = async {
                let alive = match roles.as_mut() {
                    Some(roles) => roles.changed().await.is_ok(),
                    None => false,
                };
                if !alive {
                    // No client, or it ended: parked until a client (a rebind) is installed.
                    installed.as_mut().await;
                }
            };
            // Until this hold's first checkpoint naming its identity is out, the loop also
            // looks again soon (a promotion still importing, a supervisor not set up yet), and
            // a tick only wakes it: the publish at the loop top is the one export per wake.
            let first_pending = leased_holder && hold_unpublished;
            let first_retry = first_publish_retry(unnamed_publishes, crate::supervisor_checkpoint::PUBLISH_EVERY);
            tokio::select! {
                _ = ticks.tick() => {
                    if first_pending {
                        continue;
                    }
                }
                () = role_changed => continue,
                () = tokio::time::sleep(first_retry), if first_pending => continue,
            }
            let holder = lease_handle().is_some_and(|handle| handle.is_holder_now());
            let Some(launch) = supervisor_launch() else { continue };
            if holder {
                publish_for_hold(&launch, &mut hold_unpublished, &mut unnamed_publishes).await;
            } else {
                crate::supervisor_move::pull_from_holder().await;
            }
        }
    })
}

/// A person starts the stopped hub from another surface. `by` names who, as for a lane pause.
/// Like `ferryx hub start`, it never restarts the daemon, so live PTY sessions stay up.
pub async fn start_supervisor(state: &RemoteGatewayState, by: &str) -> Result<bool, HubStartError> {
    ensure_open().await;
    let (Some((_, running)), Some(launch)) = (supervisor_view(), supervisor_launch()) else {
        return Err(HubStartError::Unavailable);
    };
    let started = start_generation(&running, &launch).await?;
    tracing::info!(by, started, "supervisor hub start requested");
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "hub": "started" }),
    );
    Ok(started)
}

/// Why a lane was not paused or resumed.
#[derive(Debug, thiserror::Error)]
pub enum LanePauseError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("lane not found: {0}")]
    NotFound(String),
    /// The lane is closed, failed or verified done; its pause no longer means anything.
    #[error("cannot pause or resume a {0} lane")]
    Ended(&'static str),
    #[error("{0}")]
    Storage(String),
    /// The lane is a supervisor goal's: the shared supervisor service answered (FORBIDDEN from
    /// a pane, a revision conflict, SUPERVISOR_OWNED for an adopted lane, ...).
    #[error("{0}")]
    Supervisor(ferryx_hub::supervisor::request::RequestFailure),
}

/// What the transport knows about a lane-pause caller. `peer_refusal` is the daemon's pane
/// peer check; it applies only when the lane is a supervisor goal's, so a legacy lane pause
/// keeps its pre-existing semantics everywhere.
#[derive(Debug, Clone, Default)]
pub struct PauseGate {
    pub peer_refusal: Option<String>,
}

/// A person pauses or resumes one lane. `by` names who: `desktop`, or `remote:<deviceId>` for
/// a paired phone. Returns whether the call changed the lane (false when it already was so).
pub async fn set_lane_paused(
    state: &RemoteGatewayState,
    lane_key: &str,
    paused: bool,
    by: &str,
) -> Result<bool, LanePauseError> {
    set_lane_paused_gated(state, lane_key, paused, by, PauseGate::default()).await
}

/// [`set_lane_paused`] behind the transport's peer gate. A supervisor goal's lane is paused or
/// resumed through the shared supervisor service (revision bump, `paused` run state); every
/// other lane keeps the legacy lane pause.
pub async fn set_lane_paused_gated(
    state: &RemoteGatewayState,
    lane_key: &str,
    paused: bool,
    by: &str,
    gate: PauseGate,
) -> Result<bool, LanePauseError> {
    use ferryx_hub::lanes::state::LaneStatus;
    use ferryx_hub::supervisor::request::{self, RequestContext, RequestFailure};
    // Every lane, supervisor-owned or legacy, is paused on the holder.
    if let Some(refusal) = standby_refusal() {
        return Err(LanePauseError::Supervisor(refusal));
    }
    if let Ok((pool, owner, control)) = supervisor_service(state).await {
        let owned = ferryx_hub::supervisor::supervisor_owns_lane(&pool, lane_key)
            .await
            .map_err(|error| LanePauseError::Storage(error.to_string()))?;
        if owned {
            if let Some(message) = gate.peer_refusal {
                return Err(LanePauseError::Supervisor(RequestFailure::new(
                    "FORBIDDEN",
                    message,
                )));
            }
            let owner = owner.ok_or_else(|| {
                LanePauseError::Supervisor(RequestFailure::new(
                    "UNAUTHORIZED",
                    "this installation has no single supervisor owner",
                ))
            })?;
            let adapter = if by.starts_with("remote:") {
                ferryx_hub::supervisor::ChannelProvider::Phone
            } else {
                ferryx_hub::supervisor::ChannelProvider::Desktop
            };
            let context = RequestContext {
                principal: owner,
                adapter,
                channel_binding_id: None,
                control,
                memory: None,
                runtime: generation_runtime(),
            };
            match request::lane_pause(&pool, &context, lane_key, paused).await {
                Ok(Some(changed)) => {
                    crate::remote::server::agent_control_service::publish_supervisor_changed(
                        state,
                        json!({ "laneKey": lane_key, "by": by }),
                    );
                    return Ok(changed);
                }
                Ok(None) => {}
                Err(failure) => return Err(LanePauseError::Supervisor(failure)),
            }
        }
    }
    let Some((hub, _)) = supervisor_view() else {
        return Err(LanePauseError::Unavailable);
    };
    let status = ferryx_hub::lanes::state::status_of(&hub.pool, lane_key)
        .await
        .map_err(|error| LanePauseError::Storage(error.to_string()))?
        .ok_or_else(|| LanePauseError::NotFound(lane_key.to_owned()))?;
    match status {
        LaneStatus::Closed | LaneStatus::Failed | LaneStatus::VerifiedDone => {
            return Err(LanePauseError::Ended(status.as_str()));
        }
        LaneStatus::Queued
        | LaneStatus::Working
        | LaneStatus::Blocked
        | LaneStatus::DoneClaimed
        | LaneStatus::NotDone => {}
    }
    let changed = if paused {
        ferryx_hub::lanes::pause::pause(&hub.pool, &generation_runtime(), lane_key, by).await
    } else {
        ferryx_hub::lanes::pause::resume(&hub.pool, lane_key).await
    }
    .map_err(|error| LanePauseError::Storage(error.to_string()))?;
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "laneKey": lane_key }),
    );
    Ok(changed)
}

/// Capability a daemon advertises once it serves the direct supervisor controls: the global
/// pause, the enablement settings and the action undo (`SupervisorGlobalPause`,
/// `SupervisorSettings`, `SupervisorActionUndo`, `AgentControlEnableOwner`).
pub const SUPERVISOR_CONTROL_CAPABILITY: &str = "supervisorControlV1";

/// Why a direct supervisor control did not run.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorControlError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    /// Enabling is bound to the owner's home, and neither `OMO_HOME` nor a home directory is set.
    #[error("no owner home directory: set OMO_HOME or HOME")]
    NoOwnerHome,
    #[error("{0}")]
    Storage(String),
    #[error("{0}")]
    Undo(ferryx_hub::supervisor::undo::UndoError),
}

impl SupervisorControlError {
    /// The stable wire code a refusal carries.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "SUPERVISOR_UNAVAILABLE",
            Self::NoOwnerHome => "INVALID_REQUEST",
            Self::Storage(_) => "INTERNAL",
            Self::Undo(error) => error.code(),
        }
    }
}

/// The pool the direct controls read and write: the hub's, or the test hub's.
async fn control_pool(
    state: &RemoteGatewayState,
) -> Result<ferryx_hub::goals::SqlitePool, SupervisorControlError> {
    supervisor_service(state)
        .await
        .map(|(pool, _, _)| pool)
        .map_err(|_| SupervisorControlError::Unavailable)
}

fn control_storage(error: impl std::fmt::Display) -> SupervisorControlError {
    SupervisorControlError::Storage(error.to_string())
}

/// The owner pauses (`true`) or resumes (`false`) every supervisor action at once. This is the
/// hub-wide flag ([`ferryx_hub::control::set_paused`]), not one lane's pause. It never goes
/// through the engine and never touches a PTY. Returns whether the flag changed.
pub async fn set_supervisor_paused(
    state: &RemoteGatewayState,
    paused: bool,
    by: &str,
) -> Result<bool, SupervisorControlError> {
    let pool = control_pool(state).await?;
    let was = ferryx_hub::control::is_paused(&pool).await.map_err(control_storage)?;
    ferryx_hub::control::set_paused(&pool, paused).await.map_err(control_storage)?;
    tracing::info!(by, paused, "supervisor pause changed");
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "paused": paused, "by": by }),
    );
    Ok(was != paused)
}

/// The persisted supervisor settings as the owner sees them. `enabled` is the effective answer:
/// the owner turned it on AND this daemon resolves the same owner home (`OMO_HOME`, else
/// `<home>/.omo`). `requested` is the stored switch alone. `removeAll` defaults off.
/// With `enabled` set, the switch is saved first (stamping the current owner home).
pub async fn supervisor_settings(
    state: &RemoteGatewayState,
    enabled: Option<bool>,
) -> Result<Value, SupervisorControlError> {
    use ferryx_hub::supervisor::settings;
    let pool = control_pool(state).await?;
    let home = settings::current_owner_home();
    if let Some(enabled) = enabled {
        let home = home.as_deref().ok_or(SupervisorControlError::NoOwnerHome)?;
        settings::set_enabled(&pool, enabled, home).await.map_err(control_storage)?;
        crate::remote::server::agent_control_service::publish_supervisor_changed(
            state,
            json!({ "enabled": enabled }),
        );
    }
    let saved = settings::load(&pool).await.map_err(control_storage)?;
    let effective = settings::is_enabled(&pool, home.as_deref()).await.map_err(control_storage)?;
    Ok(json!({
        "enabled": effective,
        "requested": saved.enabled,
        "removeAll": saved.remove_all,
        "ownerHome": saved.owner_home,
        "currentOwnerHome": home,
    }))
}

/// Whether an undo handle of this kind belongs to the autonomy service (an autonomous answer
/// taken back) rather than the action log and rule store (`restoreRule`).
fn undo_belongs_to_autonomy(kind: &str) -> bool {
    kind == ferryx_hub::supervisor::autonomy::RESTORE_DECISION
}

/// The one hub an undo acts on: its pool and the autonomy service opened over that same hub,
/// both resolved before anything is read. A standby, a daemon without a hub, or a hub whose
/// autonomy service is not open is `SUPERVISOR_UNAVAILABLE`. The routes' test hub is a hub with
/// no autonomy service: only its rule undo runs.
fn undo_hub(
    state: &RemoteGatewayState,
) -> Result<
    (ferryx_hub::goals::SqlitePool, Option<Arc<ferryx_hub::supervisor::autonomy::Autonomy>>),
    SupervisorControlError,
> {
    if standby_refusal().is_some() {
        return Err(SupervisorControlError::Unavailable);
    }
    #[cfg(test)]
    if let Some((pool, _)) = state.supervisor_test_hub.read().clone() {
        return Ok((pool, None));
    }
    let _ = state;
    let (hub, _) = supervisor_view().ok_or(SupervisorControlError::Unavailable)?;
    let autonomy = panel_autonomy::installed_for(&hub).ok_or(SupervisorControlError::Unavailable)?;
    Ok((hub.pool.clone(), Some(autonomy)))
}

/// The panel's Undo on one action-log line: runs the entry's undo handle. `restoreDecision`
/// goes to the installed autonomy service (it reopens the decision card); every other kind goes
/// through the T2 action log and rule store (`restoreRule`). Both clear the handle once, so a
/// second undo is `NOT_FOUND`. A handle nobody can reverse is `UNSUPPORTED`; a spent or missing
/// one is `NOT_FOUND`; a hub without its autonomy service is `SUPERVISOR_UNAVAILABLE`, checked
/// before the log is read (see [`undo_hub`]).
pub async fn undo_supervisor_action(
    state: &RemoteGatewayState,
    id: i64,
) -> Result<(), SupervisorControlError> {
    use ferryx_hub::supervisor::panel_contract::ActionLog;
    use ferryx_hub::supervisor::undo::{ActionUndo, LoggedUndo};
    use ferryx_hub::supervisor::{activity::SqliteActionLog, rules::SqliteRuleStore};
    ensure_open().await;
    let (pool, autonomy) = undo_hub(state)?;
    let log = SqliteActionLog::new(pool.clone());
    let decision = log
        .list_today(0)
        .await
        .map_err(control_storage)?
        .into_iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| entry.undo)
        .is_some_and(|handle| undo_belongs_to_autonomy(&handle.kind));
    if decision {
        let autonomy = autonomy.ok_or(SupervisorControlError::Unavailable)?;
        autonomy.undo(id).await.map_err(SupervisorControlError::Undo)?;
        crate::remote::server::agent_control_service::publish_supervisor_changed(
            state,
            json!({ "actionId": id }),
        );
        return Ok(());
    }
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64)
    };
    let rules = SqliteRuleStore::open(pool.clone(), now_ms()).await.map_err(control_storage)?;
    let undo = LoggedUndo::new(
        Arc::new(log),
        Arc::new(rules),
        Arc::new(now_ms),
    );
    undo.undo(id).await.map_err(SupervisorControlError::Undo)?;
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "actionId": id }),
    );
    Ok(())
}

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorGoal`.
pub const SUPERVISOR_GOAL_CAPABILITY: &str = "supervisorGoalV1";

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorEngine`.
pub const SUPERVISOR_ENGINE_CAPABILITY: &str = "supervisorEngineV1";

/// Why a supervisor engine action was refused: the engine's typed fault (`MHC_*`, including
/// `MHC_NOT_RUNNING` when this daemon owns no engine) or an unavailable judge.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorEngineError {
    #[error("{0}")]
    Fault(ferryx_hub::meta::mhc_fault::SupervisorFault),
    /// The hub database is not open yet, so an assessment could not be recorded.
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("{0}")]
    Judge(String),
}

impl SupervisorEngineError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Fault(fault) => fault.code(),
            Self::Unavailable => "SUPERVISOR_UNAVAILABLE",
            Self::Judge(_) => "JUDGE_UNAVAILABLE",
        }
    }
}

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorRequestV1`.
pub const SUPERVISOR_REQUEST_CAPABILITY: &str = "supervisorRequestV1";

/// Which adapter a supervisor request reached the shared service through, recorded as the
/// request's source adapter. The principal is always the installation owner, derived by the
/// daemon: `Desktop` is the desktop app, `Cli` the owner's `ferryx-cli` and `Mcp` the
/// `ferryx-cli mcp` server forwarding for an MCP client (all over the owner socket, behind
/// its pane peer check); `Remote` a paired device the gateway authorized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorCaller {
    Desktop,
    Cli,
    Mcp,
    Remote { device_id: String },
}

impl SupervisorCaller {
    fn adapter(&self) -> ferryx_hub::supervisor::ChannelProvider {
        use ferryx_hub::supervisor::ChannelProvider;
        match self {
            Self::Desktop => ChannelProvider::Desktop,
            Self::Cli => ChannelProvider::Cli,
            Self::Mcp => ChannelProvider::Mcp,
            Self::Remote { .. } => ChannelProvider::Phone,
        }
    }
}

impl From<ferryx_hub::goals::GoalError> for SupervisorEngineError {
    fn from(error: ferryx_hub::goals::GoalError) -> Self {
        match error {
            ferryx_hub::goals::GoalError::SupervisorFault(fault) => Self::Fault(fault),
            other => Self::Judge(other.to_string()),
        }
    }
}

/// The engine side of [`supervisor_engine`]: the installed engine's snapshot, and for
/// `Assess` one structured judgment through the supervisor judge, which records its
/// `judge_calls` row in `pool` (an assessment without the hub pool is refused, never left
/// unrecorded). Only the installed mhc engine answers; with none installed the action is
/// `MHC_NOT_RUNNING` and no other model is asked. Nothing is written to goals or dispatches
/// and nothing is typed into a pane.
async fn engine_view(
    installed: Option<ferryx_hub::meta::mhc_supervisor::MhcSupervisor>,
    pool: Option<ferryx_hub::goals::SqlitePool>,
    control: Option<Arc<dyn AgentControl>>,
    action: crate::daemon::protocol::SupervisorEngineAction,
) -> Result<Value, SupervisorEngineError> {
    use crate::daemon::protocol::SupervisorEngineAction as Action;
    let Some(supervisor) = installed else {
        return Err(SupervisorEngineError::Fault(
            ferryx_hub::meta::mhc_fault::SupervisorFault::not_running(
                "no mhc supervisor engine is installed in this daemon",
            ),
        ));
    };
    let assessment = match action {
        Action::Status => None,
        Action::Assess { prompt } => {
            let pool = pool.ok_or(SupervisorEngineError::Unavailable)?;
            let judge = ferryx_hub::judge::Judge::from_config(ferryx_hub::judge::typesafe_from_env())
                .with_fallback(Arc::new(supervisor.model()))
                .with_pool(pool);
            let reply = ferryx_hub::usage::with_cause(
                ferryx_hub::usage::CallCause::new("owner_probe"),
                judge.structured(ferryx_hub::judge::Purpose::GapAssess, &prompt),
            )
            .await;
            match reply {
                Ok(reply) => Some(json!({ "purpose": "gap_assess", "reply": reply })),
                Err(error) => {
                    let error = SupervisorEngineError::from(error);
                    tracing::warn!(code = error.code(), %error, "a supervisor engine assessment failed");
                    return Err(error);
                }
            }
        }
        Action::AssessGoal { goal_id } => {
            let pool = pool.ok_or(SupervisorEngineError::Unavailable)?;
            let control = control.ok_or(SupervisorEngineError::Unavailable)?;
            let judge = ferryx_hub::judge::Judge::from_config(ferryx_hub::judge::typesafe_from_env())
                .with_fallback(Arc::new(supervisor.model()))
                .with_pool(pool.clone());
            Some(assess_goal(&pool, &judge, control.as_ref(), &goal_id).await?)
        }
    };
    let mut view = json!({ "engine": supervisor.engine_snapshot().await });
    if let (Some(assessment), Some(fields)) = (assessment, view.as_object_mut()) {
        fields.insert("assessment".into(), assessment);
    }
    Ok(view)
}

/// One goal's real gap assessment through `judge`: the prompt the goal loop builds (stable
/// instruction prefix, then the goal's contract, evidence and recent turns), attributed to the
/// goal (`owner_assess`). Reads only; the assessment is returned, never applied.
async fn assess_goal(
    pool: &ferryx_hub::goals::SqlitePool,
    judge: &ferryx_hub::judge::Judge,
    control: &dyn AgentControl,
    goal_id: &str,
) -> Result<Value, SupervisorEngineError> {
    use ferryx_hub::goals::{assess, contract, evidence, prompts, turns};
    let unknown = || SupervisorEngineError::Judge(format!("NOT_FOUND: goal {goal_id} has no lane contract"));
    let goal = ferryx_hub::supervisor::goal_of(pool, goal_id)
        .await
        .map_err(|error| SupervisorEngineError::Judge(error.to_string()))?
        .ok_or_else(unknown)?;
    let contract = contract::contract_of(pool, &goal.lane_key).await?.ok_or_else(unknown)?;
    let bundle = evidence::collect(pool, control, &goal.lane_key).await?;
    let recent = turns::turns_of(pool, &goal.lane_key).await?;
    let prompt = prompts::gap_assess_prompt(&contract, &bundle, &recent);
    let prefix = ferryx_hub::usage::split_prompt(&prompt).map(|(prefix, _)| prefix.to_owned());
    let cause = ferryx_hub::usage::CallCause::new("owner_assess").goal(goal_id, Some(goal.revision));
    let assessment = ferryx_hub::usage::with_cause(cause, assess::assess(judge, &contract, &bundle, &recent)).await?;
    Ok(json!({
        "purpose": "gap_assess",
        "goalId": goal_id,
        "goalRevision": goal.revision,
        "laneKey": goal.lane_key,
        "prefixSha256": prefix.as_deref().map(ferryx_hub::usage::sha256_hex),
        "promptBytes": prompt.len(),
        "assessment": assessment,
    }))
}

/// Reads the retained mhc supervisor engine or asks it for one structured judgment, and adds
/// the supervisor's recent pane input (`actions`, as in [`supervisor_snapshot`]) so a caller
/// can see that nothing was typed. `hubOpen` says whether the hub database is open, which an
/// assessment needs to record its `judge_calls` row. `supervisorIdentities` are the hub's
/// supervisor identity rows (read-only; null while the hub is not open or the read failed), so
/// the identity the engine serves can be compared across engine and daemon restarts.
pub async fn supervisor_engine(
    state: &RemoteGatewayState,
    action: crate::daemon::protocol::SupervisorEngineAction,
) -> Result<Value, SupervisorEngineError> {
    ensure_open().await;
    let pool = supervisor_view().map(|(hub, _)| hub.pool.clone());
    let control = supervisor_view().map(|(hub, _)| Arc::clone(&hub.control));
    let hub_open = pool.is_some();
    // engine_view refuses first (MHC_NOT_RUNNING) when no engine is installed, so the identity
    // rows are read only for a view that is returned.
    let mut view = engine_view(ferryx_hub::meta::mhc_supervisor::installed(), pool.clone(), control, action).await?;
    let identities = match &pool {
        Some(pool) => match ferryx_hub::supervisor::identities(pool).await {
            Ok(rows) => json!(rows),
            Err(error) => {
                tracing::warn!(%error, "supervisor engine view could not read the supervisor identities");
                Value::Null
            }
        },
        None => Value::Null,
    };
    let actions = supervisor_snapshot(state).await.get("actions").cloned().unwrap_or_else(|| json!([]));
    if let Some(fields) = view.as_object_mut() {
        fields.insert("actions".into(), actions);
        fields.insert("hubOpen".into(), json!(hub_open));
        fields.insert("supervisorIdentities".into(), identities);
    }
    Ok(view)
}

/// The hub pool and its owner principal for the shared supervisor service, or
/// SUPERVISOR_UNAVAILABLE (503) when this daemon has no open hub. The owner is the
/// installation's one supervisor identity: callers here are the owner's own processes or
/// devices the gateway already authorized, never a body-supplied actor.
async fn supervisor_service(
    state: &RemoteGatewayState,
) -> Result<
    (
        ferryx_hub::goals::SqlitePool,
        Option<String>,
        Option<Arc<dyn AgentControl>>,
    ),
    ferryx_hub::supervisor::request::RequestFailure,
> {
    use ferryx_hub::supervisor::request::RequestFailure;
    ensure_open().await;
    // A standby never serves supervisor state: requests, conversation, memory and pause go
    // to the holder, named in the refusal (409 SUPERVISOR_STANDBY). Checked first, so the
    // routes' test hub below answers the same refusal on standby.
    if let Some(refusal) = standby_refusal() {
        return Err(refusal);
    }
    #[cfg(test)]
    let test_hub = state.supervisor_test_hub.read().clone();
    #[cfg(test)]
    if let Some((pool, owner)) = test_hub {
        return Ok((pool, Some(owner), None));
    }
    let _ = state;
    let Some((hub, _)) = supervisor_view() else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor hub is not open in this daemon",
        ));
    };
    let owner = ferryx_hub::supervisor::admission::installation_owner(&hub.pool)
        .await
        .ok();
    Ok((hub.pool.clone(), owner, Some(Arc::clone(&hub.control))))
}

/// Serves one supervisor request envelope through the hub's shared service, the same one MCP
/// `supervisor.request` uses. A mutation tells the Supervisor views to refetch.
pub async fn supervisor_request(
    state: &RemoteGatewayState,
    caller: SupervisorCaller,
    envelope: Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::{self, RequestContext, RequestFailure};
    // A malformed envelope is refused before the hub is even consulted.
    request::parse_envelope(envelope.clone())?;
    // On standby the owner's CLI/MCP request runs on the holder over the paired channel; a
    // phone is answered 409 with the holder instead, so it switches to it.
    if let (Some(holder), false) = (current_holder(), matches!(caller, SupervisorCaller::Remote { .. })) {
        let hosts = holder_link::DaemonPairedHosts(DaemonClient::new());
        return holder_link::LINK
            .forward(
                &holder,
                &hosts,
                &holder_link::AccountService,
                crate::paired_host::client::Operation::SupervisorRequest { envelope },
            )
            .await;
    }
    let (pool, owner, control) = supervisor_service(state).await?;
    let owner = owner.ok_or_else(|| {
        RequestFailure::new(
            "UNAUTHORIZED",
            "this installation has no single supervisor owner",
        )
    })?;
    let context = RequestContext {
        principal: owner,
        adapter: caller.adapter(),
        channel_binding_id: None,
        control,
        memory: ferryx_hub::meta::mhc_supervisor::installed_memory(),
        runtime: generation_runtime(),
    };
    let answer = request::handle(&pool, &context, envelope).await?;
    let mut payload =
        json!({ "supervisorRequest": answer.get("action").cloned().unwrap_or(Value::Null) });
    if let (Some(fields), Some(goal)) = (payload.as_object_mut(), answer.get("goalId")) {
        fields.insert("goalId".into(), goal.clone());
    }
    if let SupervisorCaller::Remote { device_id } = &caller {
        if let Some(fields) = payload.as_object_mut() {
            fields.insert("by".into(), json!(format!("remote:{device_id}")));
        }
    }
    crate::remote::server::agent_control_service::publish_supervisor_changed(state, payload);
    Ok(answer)
}

/// The owner-message provenance of one project after a cursor.
pub async fn supervisor_conversation(
    state: &RemoteGatewayState,
    caller: SupervisorCaller,
    project_id: &str,
    after: i64,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::{self, RequestContext, RequestFailure};
    let (pool, owner, _) = supervisor_service(state).await?;
    let owner = owner.ok_or_else(|| {
        RequestFailure::new(
            "UNAUTHORIZED",
            "this installation has no single supervisor owner",
        )
    })?;
    let context = RequestContext {
        principal: owner,
        adapter: caller.adapter(),
        channel_binding_id: None,
        control: None,
        memory: None,
        runtime: generation_runtime(),
    };
    request::conversation(&pool, &context, project_id, after).await
}

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorConverseV1`.
pub const SUPERVISOR_CONVERSE_CAPABILITY: &str = "supervisorConverseV1";

/// The installed mhc engine as one app request's conversation: the turn registers the owner's
/// message with `app_work::converse`, so the work tools the turn calls (submit and the session
/// tools) act for the installation's owner and only while this turn is live.
struct AppTurnEngine {
    supervisor: ferryx_hub::meta::mhc_supervisor::MhcSupervisor,
    request_id: String,
    owner_text: String,
    question_id: Option<String>,
}

#[async_trait]
impl ferryx_hub::supervisor::transcript::AppConversation for AppTurnEngine {
    async fn converse(
        &self,
        scope: &ferryx_hub::meta::mhc_profile::ConversationScope,
        message: &str,
    ) -> Result<String, ferryx_hub::meta::mhc_fault::SupervisorFault> {
        debug_assert_eq!(scope, &ferryx_hub::supervisor::app_work::app_scope());
        if let Some(question_id) = &self.question_id {
            ferryx_hub::supervisor::app_work::converse_for_question(
                &self.supervisor,
                &self.request_id,
                &self.owner_text,
                question_id,
                message,
            )
            .await
        } else {
            ferryx_hub::supervisor::app_work::converse(
                &self.supervisor,
                &self.request_id,
                &self.owner_text,
                message,
            )
            .await
        }
    }
}

/// The supervisor conversation the app channel talks to for one request: the installed mhc
/// engine, through the turn-token helper.
fn app_conversation(
    state: &RemoteGatewayState,
    input: &ferryx_hub::supervisor::transcript::ConverseInput,
) -> Option<Arc<dyn ferryx_hub::supervisor::transcript::AppConversation>> {
    #[cfg(test)]
    if let Some(engine) = state.supervisor_test_engine.read().clone() {
        return Some(engine);
    }
    let _ = state;
    ferryx_hub::meta::mhc_supervisor::installed().map(|supervisor| {
        Arc::new(AppTurnEngine {
            supervisor,
            request_id: input.request_id.clone(),
            owner_text: input.text.trim().to_owned(),
            question_id: input.question_id.clone(),
        }) as Arc<dyn ferryx_hub::supervisor::transcript::AppConversation>
    })
}

/// The standing-rule store `supervisor_converse` writes rule changes to: the current hub's,
/// once its autonomy service is installed. Without one a rule change is refused, never faked.
fn rule_store(
    state: &RemoteGatewayState,
) -> Option<Arc<dyn ferryx_hub::supervisor::panel_contract::RuleStore>> {
    #[cfg(test)]
    if let Some(store) = state.supervisor_test_rules.read().clone() {
        return Some(store);
    }
    let _ = state;
    panel_autonomy::rule_store()
}

/// One owner message from the panel composer and the supervisor's reply, both stored in the app
/// transcript. Without the engine nothing is stored and the answer is `MHC_NOT_RUNNING`.
/// The reply tells the Supervisor views to refetch, and so does every row stored while the turn
/// runs: the owner's message is announced at once, not after the whole turn.
pub async fn supervisor_converse(
    state: &RemoteGatewayState,
    caller: SupervisorCaller,
    input: ferryx_hub::supervisor::transcript::ConverseInput,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::{RequestContext, RequestFailure};
    use ferryx_hub::supervisor::transcript;
    let (pool, owner, _) = supervisor_service(state).await?;
    let Some(owner) = owner else {
        return Err(RequestFailure::new(
            "UNAUTHORIZED",
            "this installation has no single supervisor owner",
        ));
    };
    let Some(engine) = app_conversation(state, &input) else {
        return Err(RequestFailure::new(
            "MHC_NOT_RUNNING",
            "no mhc supervisor engine is installed in this daemon; nothing was stored",
        ));
    };
    let rules = rule_store(state);
    // A fresh owner turn teaches the owner's memory through the engine, off the reply's path.
    // The surface is the caller's: the desktop app for a local caller, the phone for a remote one.
    let learning = RequestContext {
        principal: owner,
        adapter: caller.adapter(),
        channel_binding_id: None,
        control: None,
        memory: ferryx_hub::meta::mhc_supervisor::installed_memory(),
        runtime: generation_runtime(),
    };
    let announce = || {
        let mut payload = json!({ "supervisorConverse": input.request_id });
        if let SupervisorCaller::Remote { device_id } = &caller {
            if let Some(fields) = payload.as_object_mut() {
                fields.insert("by".into(), json!(format!("remote:{device_id}")));
            }
        }
        crate::remote::server::agent_control_service::publish_supervisor_changed(state, payload);
    };
    let ctx = transcript::Converse {
        pool: &pool,
        engine: engine.as_ref(),
        // The obligation this turn opens carries the surface the request came from, so a phone
        // turn is not recorded (and re-armed on restart) as the app's.
        adapter: caller.adapter(),
        rules: rules.as_deref(),
        flights: &state.supervisor_flights,
        now: &transcript::now_ms,
        changed: &announce,
        learning: Some(&learning),
    };
    transcript::converse(&ctx, &input).await
}

/// One page of the app transcript after `cursor` (a message id; 0 starts from the beginning).
pub async fn supervisor_transcript(
    state: &RemoteGatewayState,
    cursor: i64,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    let (pool, _, _) = supervisor_service(state).await?;
    ferryx_hub::supervisor::transcript::page(&pool, cursor, ferryx_hub::supervisor::transcript::PAGE_LIMIT).await
}

/// The owner's native memory receipts with their provenance, read from the installed mhc
/// engine. A closed hub is SUPERVISOR_UNAVAILABLE; a daemon without the engine is
/// MEMORY_UNAVAILABLE, never an empty success.
pub async fn supervisor_memory(
    state: &RemoteGatewayState,
    caller: SupervisorCaller,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::{self, RequestContext, RequestFailure};
    let (pool, owner, _) = supervisor_service(state).await?;
    let owner = owner.ok_or_else(|| {
        RequestFailure::new(
            "UNAUTHORIZED",
            "this installation has no single supervisor owner",
        )
    })?;
    let context = RequestContext {
        principal: owner,
        adapter: caller.adapter(),
        channel_binding_id: None,
        control: None,
        memory: ferryx_hub::meta::mhc_supervisor::installed_memory(),
        runtime: generation_runtime(),
    };
    request::memory_receipts(&pool, &context).await
}

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorReadV1`.
pub const SUPERVISOR_READ_CAPABILITY: &str = "supervisorReadV1";

/// Lifecycle storage on this daemon's own hub only (never forwards). Used by remote
/// endpoints (`POST /api/v1/supervisor/lane-lifecycle`, `GET /api/v1/workspace/sidebar`) so a
/// forwarded request never loops back out of a standby.
pub async fn lane_lifecycle_local(
    operation: &str,
    body: Value,
) -> Result<(u16, Value), ferryx_hub::supervisor::request::RequestFailure> {
    ensure_open().await;
    if let Some(refusal) = standby_refusal() {
        return Err(refusal);
    }
    let Some((hub, _)) = supervisor_view() else {
        return Err(ferryx_hub::supervisor::request::RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor hub is not open in this daemon",
        ));
    };
    Ok(ferryx_hub::lanes::lifecycle_api::desktop_request(hub.pool.clone(), operation, body).await)
}

async fn forward_lane_lifecycle_with(
    link: &holder_link::HolderLink,
    holder: &holder_link::Holder,
    hosts: &dyn holder_link::PairedHosts,
    account: &dyn holder_link::AccountGrants,
    operation: &str,
    body: Value,
) -> Result<(u16, Value), ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::RequestFailure;
    let envelope = link
        .forward(
            holder,
            hosts,
            account,
            crate::paired_host::client::Operation::LaneLifecycle {
                operation: operation.to_owned(),
                body,
            },
        )
        .await?;
    let Some(status) = envelope
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
    else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "invalid lane lifecycle response from supervisor holder",
        ));
    };
    let Some(value) = envelope.get("value").cloned() else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "invalid lane lifecycle response from supervisor holder",
        ));
    };
    Ok((status, value))
}

/// Lifecycle storage belongs to the hub holding the supervisor lease. On standby this forwards
/// over the paired-host channel to the holder (never touching a stale local database); when no
/// holder is paired or reachable, it returns `SUPERVISOR_STANDBY` or `SUPERVISOR_UNAVAILABLE`.
pub async fn lane_lifecycle(
    operation: &str,
    body: Value,
) -> Result<(u16, Value), ferryx_hub::supervisor::request::RequestFailure> {
    if let Some(holder) = current_holder() {
        let Some(hosts) = crate::supervisor_move::installed_hosts() else {
            return Err(ferryx_hub::holder::standby_failure(
                holder.machine_id.as_deref(),
                holder.label.as_deref(),
            ));
        };
        return forward_lane_lifecycle_with(
            &holder_link::LINK,
            &holder,
            &holder_link::ServicePairedHosts(hosts),
            &holder_link::AccountService,
            operation,
            body,
        )
        .await;
    }
    lane_lifecycle_local(operation, body).await
}

/// The desktop's read of the unified supervisor besides the snapshot: the same conversation
/// page and memory view the remote `GET /api/v1/supervisor/{conversation,memory}` routes serve.
pub async fn supervisor_read(
    state: &Arc<RemoteGatewayState>,
    request: crate::daemon::protocol::SupervisorReadAction,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use crate::daemon::protocol::SupervisorReadAction;
    match request {
        SupervisorReadAction::Conversation { project_id, after } => {
            supervisor_conversation(state, SupervisorCaller::Desktop, &project_id, after.unwrap_or(0)).await
        }
        SupervisorReadAction::Memory => supervisor_memory(state, SupervisorCaller::Desktop).await,
        SupervisorReadAction::Transcript { cursor } => supervisor_transcript(state, cursor.unwrap_or(0)).await,
        SupervisorReadAction::Panel => Ok(json!(supervisor_panel(state).await)),
        SupervisorReadAction::Prs => Ok(json!(supervisor_prs().unwrap_or(
            ferryx_hub::supervisor::pr_lane::PrLane {
                prs: Vec::new(),
                outage: None,
                refreshed_at_ms: 0,
            }
        ))),
        SupervisorReadAction::Fleet => Ok(json!({ "sessions": panel_autonomy::fleet_sessions(state).await })),
        SupervisorReadAction::Role => Ok(supervisor_role()),
    }
}

/// The label the panel shows for this computer.
const LOCAL_FLEET_LABEL: &str = "This computer";

/// The panel's log window: action entries updated in the last day.
const PANEL_LOG_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
}

/// This computer's sessions in the fleet shape (`GET /api/v1/fleet/sessions`).
///
/// This computer only, mapped exactly as the hub's `fleet::merge_sessions` maps one machine of
/// many. A failed local list is a stale, empty machine rather than an error. Readers of the
/// whole fleet use [`panel_autonomy::fleet_sessions`], which adds the paired hosts.
pub async fn local_fleet_sessions(state: &Arc<RemoteGatewayState>) -> Vec<ferryx_hub::supervisor::panel_contract::FleetSession> {
    let host_id = crate::remote::reference_chat::files::reference_host_id();
    let entry = match crate::remote::server::agent_control_service::handle(state, AgentControlOp::List).await {
        Ok(result) => ferryx_hub::fleet::InventoryEntry {
            host_id: host_id.clone(),
            sessions: result
                .get("sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            error: None,
            stale: false,
        },
        Err(error) => ferryx_hub::fleet::InventoryEntry {
            host_id: host_id.clone(),
            sessions: Vec::new(),
            error: Some(error.message),
            stale: true,
        },
    };
    let labels = std::collections::HashMap::from([(host_id, LOCAL_FLEET_LABEL.to_string())]);
    ferryx_hub::fleet::merge_sessions(&labels, &[entry], unix_ms())
}

/// One local session in the fleet shape, read now, with its pending prompt and last assistant
/// line. Only owner-scoped event frames carry it.
pub async fn local_fleet_session(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Option<ferryx_hub::supervisor::panel_contract::FleetSession> {
    local_fleet_session_over(state, session_id, &panel_autonomy::panel_sources()).await
}

/// [`local_fleet_session`] with its attention overlaid from `sources` (handling entries and
/// pending decisions), the same rule the panel snapshot applies.
pub(crate) async fn local_fleet_session_over(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    sources: &ferryx_hub::fleet::PanelSources,
) -> Option<ferryx_hub::supervisor::panel_contract::FleetSession> {
    let read = crate::remote::server::agent_control_service::handle(
        state,
        AgentControlOp::Read { session_id: session_id.to_string() },
    )
    .await
    .ok()?;
    let entry = read.get("session")?.clone();
    let host_id = crate::remote::reference_chat::files::reference_host_id();
    let one = ferryx_hub::fleet::InventoryEntry {
        host_id: host_id.clone(),
        sessions: vec![entry],
        error: None,
        stale: false,
    };
    let labels = std::collections::HashMap::from([(host_id, LOCAL_FLEET_LABEL.to_string())]);
    let session = ferryx_hub::fleet::merge_sessions(&labels, &[one], unix_ms()).pop()?;
    Some(ferryx_hub::fleet::overlay_attention_from_sources(session, sources, unix_ms() - PANEL_LOG_WINDOW_MS).await)
}

/// Publishes a freshly overlaid `panel.session` for `session_ref` when it is a pane of this
/// computer: its handling or decision membership changed, which moves its attention group
/// without moving its agent state. Runs on its own task; a session that cannot be read sends
/// nothing.
pub(crate) fn refresh_panel_session(
    state: std::sync::Weak<RemoteGatewayState>,
    session_ref: &ferryx_hub::supervisor::panel_contract::SessionRef,
    sources: ferryx_hub::fleet::PanelSources,
) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    if panel_autonomy::is_local_host(session_ref.host_id()) {
        let session_id = session_ref.backend_session_id().to_string();
        runtime.spawn(async move {
            let Some(state) = state.upgrade() else { return };
            let read = tokio::time::timeout(
                crate::remote::machine_events::PANEL_SESSION_READ,
                local_fleet_session_over(&state, &session_id, &sources),
            );
            if let Ok(Some(session)) = read.await {
                publish_panel_session(&session);
            }
        });
    } else {
        let session_ref = session_ref.clone();
        runtime.spawn(async move {
            let read = tokio::time::timeout(
                crate::remote::machine_events::PANEL_SESSION_READ,
                panel_autonomy::remote_fleet_session_over(&session_ref, &sources),
            );
            if let Ok(Some(session)) = read.await {
                publish_panel_session(&session);
            }
        });
    }
}

/// The supervisor pause flag the panel reports. The pause route sets it.
static PANEL_PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Event types of the owner panel channel besides `panel.session` (see
/// `docs/plans/SUPERVISOR_PANEL_CONTRACT.md`).
pub const PANEL_DECISION_EVENT: &str = "panel.decision";
pub const PANEL_ACTION_EVENT: &str = "panel.action";
pub const PANEL_RULES_EVENT: &str = "panel.rules";
pub const PANEL_PRS_EVENT: &str = "panel.prs";
pub const PANEL_LANES_EVENT: &str = "panel.lanes";

/// Owner-scoped panel frames on their way to owner event sockets. The supervisor workers that
/// own decisions, the action log and rules call the `publish_panel_*` functions below; the
/// machine events socket forwards each frame to owner subscribers only, so a prompt body never
/// reaches any other device. A frame with no subscriber is dropped: a client re-reads
/// `GET /api/v1/supervisor/panel` when it connects.
static PANEL_EVENTS: std::sync::LazyLock<tokio::sync::broadcast::Sender<Value>> =
    std::sync::LazyLock::new(|| tokio::sync::broadcast::channel(256).0);

/// A receiver of the owner panel frames published from now on.
pub fn subscribe_panel_events() -> tokio::sync::broadcast::Receiver<Value> {
    let receiver = PANEL_EVENTS.subscribe();
    PANEL_CONSUMERS_CHANGED.notify_waiters();
    receiver
}

/// Wakes work parked until a panel consumer subscribes or a generation starts (the paired-host
/// fleet sync).
static PANEL_CONSUMERS_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Whether an owner panel channel is subscribed now.
fn panel_watched() -> bool {
    PANEL_EVENTS.receiver_count() > 0
}

/// An escalation appeared (`Some`) or was resolved (`None`) for `session_ref`.
pub fn publish_panel_decision(
    session_ref: &ferryx_hub::supervisor::panel_contract::SessionRef,
    decision: Option<&ferryx_hub::supervisor::panel_contract::Escalation>,
) {
    let _ = PANEL_EVENTS.send(json!({
        "type": PANEL_DECISION_EVENT,
        "sessionRef": session_ref,
        "decision": decision,
    }));
}

/// One session's fresh fleet entry (`panel.session`), for a change that does not move its state
/// word, such as the agent dying while its screen still shows work.
pub fn publish_panel_session(session: &ferryx_hub::supervisor::panel_contract::FleetSession) {
    let _ = PANEL_EVENTS.send(json!({
        "type": "panel.session",
        "sessionRef": session.session_ref,
        "session": session,
    }));
}

/// A successful remote inventory no longer contains this session.
pub fn publish_panel_session_removed(session_ref: &ferryx_hub::supervisor::panel_contract::SessionRef) {
    let _ = PANEL_EVENTS.send(json!({ "type": "panel.sessionRemoved", "sessionRef": session_ref }));
}

/// An action-log entry was created or updated in place.
pub fn publish_panel_action(action: &ferryx_hub::supervisor::panel_contract::ActionEntry) {
    let _ = PANEL_EVENTS.send(json!({ "type": PANEL_ACTION_EVENT, "action": action }));
}

/// The standing rules list changed; `rules` is the whole new list.
pub fn publish_panel_rules(rules: &[ferryx_hub::supervisor::panel_contract::StandingRule]) {
    let _ = PANEL_EVENTS.send(json!({ "type": PANEL_RULES_EVENT, "rules": rules }));
}

/// The last pull-request lane the hub fetched; `None` until the first refresh of this process.
static PR_LANE: std::sync::RwLock<Option<ferryx_hub::supervisor::pr_lane::PrLane>> =
    std::sync::RwLock::new(None);

/// The last fetched pull-request lane (`GET supervisor/prs`); `None` before the first refresh.
pub fn supervisor_prs() -> Option<ferryx_hub::supervisor::pr_lane::PrLane> {
    PR_LANE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Stores a refreshed pull-request lane and publishes `panel.prs` when its PRs or outage moved.
/// The frame is never a push (`push_policy::classify_frame`).
pub fn publish_panel_prs(lane: &ferryx_hub::supervisor::pr_lane::PrLane) {
    let changed = {
        let mut slot = PR_LANE
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = slot.as_ref().is_none_or(|previous| !previous.same_content(lane));
        *slot = Some(lane.clone());
        changed
    };
    if changed {
        let _ = PANEL_EVENTS.send(json!({ "type": PANEL_PRS_EVENT, "lane": lane }));
    }
}

/// Last published lifecycle model. Reconnection still reads SQLite through the lifecycle API;
/// this slot only suppresses unchanged republication, just like `PR_LANE`.
static PANEL_LANES: std::sync::LazyLock<
    std::sync::RwLock<Option<ferryx_hub::lanes::lifecycle::LaneLifecycleModel>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(None));

/// Publishes rows with their canonical worktree identity, PR and effective lifecycle state.
/// `panel.prs` keeps its existing PR-list shape for desktop and phone consumers.
pub fn publish_panel_lanes(model: &ferryx_hub::lanes::lifecycle::LaneLifecycleModel) {
    let changed = {
        let mut slot = PANEL_LANES
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = slot.as_ref().is_none_or(|previous| previous != model);
        *slot = Some(model.clone());
        changed
    };
    if changed {
        let _ = PANEL_EVENTS.send(json!({ "type": PANEL_LANES_EVENT, "model": model }));
    }
}

/// The head branches live agent sessions are on, which mark a PR `agent_working`: the whole
/// fleet (this computer and paired hosts), read the way the panel reads it.
async fn live_session_branches(state: Arc<RemoteGatewayState>) -> std::collections::HashSet<String> {
    ferryx_hub::supervisor::pr_lane::live_branches(&panel_autonomy::fleet_sessions(&state).await)
}

/// Sets the supervisor pause flag the panel reports.
pub fn set_panel_paused(paused: bool) {
    PANEL_PAUSED.store(paused, std::sync::atomic::Ordering::Release);
}

/// Whether the hub is open and its generation running in this daemon.
async fn hub_running(state: &RemoteGatewayState) -> bool {
    let Some((_, running)) = supervisor_view() else {
        #[cfg(test)]
        return state.supervisor_test_hub.read().is_some();
        #[cfg(not(test))]
        {
            let _ = state;
            return false;
        }
    };
    running.lock().await.is_some() && !HUB_TASKS.is_retired()
}

/// Everything the Supervisor panel renders, in one snapshot. With no hub running it asks for
/// setup (`setupRequired`); the fleet still lists this computer's sessions.
pub async fn supervisor_panel(state: &Arc<RemoteGatewayState>) -> ferryx_hub::supervisor::panel_contract::PanelSnapshot {
    let sessions = panel_autonomy::fleet_sessions(state).await;
    // What the panel reads besides the fleet: the current hub's stores, or empty sections.
    let mut sources = panel_autonomy::panel_sources();
    // The pause the owner set is the hub's persisted flag; the in-process one only covers a
    // daemon whose hub is not open. The work list is that same hub's supervisor goals.
    let paused = match supervisor_service(state).await {
        Ok((pool, _, _)) => {
            let paused = ferryx_hub::control::is_paused(&pool).await.unwrap_or(false);
            sources.work = Some(Arc::new(ferryx_hub::supervisor::work_list::SqliteWorkList::new(pool)));
            paused
        }
        Err(_) => PANEL_PAUSED.load(std::sync::atomic::Ordering::Acquire),
    };
    ferryx_hub::fleet::assemble_panel(
        &sources,
        sessions,
        paused,
        hub_running(state).await,
        unix_ms() - PANEL_LOG_WINDOW_MS,
    )
    .await
}

/// This daemon's supervisor role for a local reader: `standby` with the holder, or serving.
fn supervisor_role() -> Value {
    match standby_holder() {
        Some((holder_machine_id, holder_label)) => json!({
            "standby": true,
            "holderMachineId": holder_machine_id,
            "holderLabel": holder_label,
        }),
        None => json!({ "standby": false, "holderMachineId": null, "holderLabel": null }),
    }
}

/// How often `ferryx-cli mcp` re-reads the daemon's supervisor role after startup. The hub
/// crate's MCP server has no per-call hook, so the role is followed on this interval: a
/// takeover elsewhere refuses this process's supervisor reads within one interval.
const MCP_ROLE_RECHECK: std::time::Duration = std::time::Duration::from_secs(5);
/// Slower role recheck interval when no supervisor lease is configured on this machine,
/// avoiding 5s IPC chatter against the daemon on single-machine hubs.
const MCP_ROLE_RECHECK_UNLEASED: std::time::Duration = std::time::Duration::from_secs(30);

/// The daemon's `role` answer, `None` when the daemon cannot be asked (absent, older, or slow).
async fn ask_daemon_role() -> Option<Value> {
    use crate::daemon::protocol::SupervisorReadAction;
    let request = DaemonRequest::SupervisorReadV1 { request: SupervisorReadAction::Role };
    let exchange = crate::cli::supervisor_goal::exchange_once(SUPERVISOR_READ_CAPABILITY, request, false);
    let answer = tokio::time::timeout(std::time::Duration::from_secs(15), exchange).await.ok()?;
    match answer {
        Ok(DaemonResponse::SupervisorReadV1Ok { value }) => Some(value),
        _ => None,
    }
}

/// Whether this machine runs a supervisor lease client: its persisted lease state exists.
fn mcp_lease_configured() -> bool {
    crate::daemon::supervisor_lease_client::lease_file_path()
        .and_then(|path| crate::daemon::supervisor_lease_client::read_persisted(&path))
        .is_some()
}

/// The refusal `ferryx-cli mcp` answers supervisor state with, from the daemon's `answer`.
/// Fails closed: with a lease client configured, a daemon that cannot answer may be a
/// standby, so supervisor state is refused (SUPERVISOR_UNAVAILABLE). Without one (an
/// unleased hub, or an install from before the lease) an unanswered role serves as before.
fn mcp_refusal(
    answer: Option<&Value>,
    lease_configured: bool,
) -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    match answer {
        Some(role) => mcp_role_refusal(role),
        None if lease_configured => Some(ferryx_hub::supervisor::request::RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the daemon did not report whether this machine holds the supervisor lease",
        )),
        None => None,
    }
}

/// Re-reads the role every [`MCP_ROLE_RECHECK`] (or [`MCP_ROLE_RECHECK_UNLEASED`] when no
/// supervisor lease is configured) and hands changed refusals to `set` (the hub crate's
/// standby state in production). A process that started on standby has no hub database open,
/// so once this machine serves it refuses until restarted instead of answering from its empty
/// store. Never returns.
async fn follow_mcp_role<A, Fut, S>(started_on_standby: bool, lease_configured: bool, mut ask: A, set: S)
where
    A: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<Value>>,
    S: Fn(Option<ferryx_hub::supervisor::request::RequestFailure>),
{
    let interval = if lease_configured { MCP_ROLE_RECHECK } else { MCP_ROLE_RECHECK_UNLEASED };
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticks.tick().await;
    let mut last_refusal: Option<Option<ferryx_hub::supervisor::request::RequestFailure>> = None;
    loop {
        ticks.tick().await;
        let answer = ask().await;
        let mut refusal = mcp_refusal(answer.as_ref(), lease_configured);
        if started_on_standby && refusal.is_none() {
            refusal = Some(ferryx_hub::supervisor::request::RequestFailure::new(
                "SUPERVISOR_UNAVAILABLE",
                "ferryx-cli mcp started without the hub database; restart it to serve supervisor state",
            ));
        }
        if last_refusal.as_ref() != Some(&refusal) {
            last_refusal = Some(refusal.clone());
            set(refusal);
        }
    }
}

/// The refusal a `role` answer means for the MCP process.
fn mcp_role_refusal(role: &Value) -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    if role["standby"].as_bool() != Some(true) {
        return None;
    }
    Some(ferryx_hub::holder::standby_failure(role["holderMachineId"].as_str(), role["holderLabel"].as_str()))
}

/// The unified supervisor's part of the snapshot: identity, engine health and every goal's
/// run state, wait reason, next trigger and revision. Additive to the legacy lane view.
async fn unified_snapshot(pool: &ferryx_hub::goals::SqlitePool) -> Value {
    let mut unified = match ferryx_hub::supervisor::request::snapshot(pool).await {
        Ok(value) => value,
        Err(error) => json!({ "identity": null, "goals": [], "error": error.to_json() }),
    };
    let health = ferryx_hub::meta::mhc_supervisor::installed()
        .map(|engine| serde_json::to_value(engine.health()).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    if let Some(fields) = unified.as_object_mut() {
        fields.insert("health".into(), health);
    }
    unified
}

/// Why a goal action was refused. Each maps to one wire code the CLI turns into an exit code.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorGoalError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("{0}")]
    NotFound(String),
    /// The state moved under the request: nothing awaits approval, a turn is in flight, the
    /// contract revision changed, or the revision was already decided.
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Storage(String),
    /// A legacy goal action on a lane that is legacy history: only an adoption moves its work.
    #[error("{0}")]
    LegacyLaneHistorical(String),
}

impl SupervisorGoalError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "SUPERVISOR_UNAVAILABLE",
            Self::NotFound(_) => "NOT_FOUND",
            Self::Conflict(_) => "REQUEST_CONFLICT",
            Self::LegacyLaneHistorical(_) => ferryx_hub::lanes::runner::LEGACY_LANE_HISTORICAL,
            Self::Invalid(_) => "INVALID_REQUEST",
            Self::Storage(_) => "INTERNAL",
        }
    }
}

impl From<ferryx_hub::goals::GoalError> for SupervisorGoalError {
    fn from(error: ferryx_hub::goals::GoalError) -> Self {
        use ferryx_hub::goals::GoalError;
        let message = error.to_string();
        match error {
            GoalError::NoContract(_) | GoalError::UnknownRequirement { .. } => Self::NotFound(message),
            GoalError::TurnInFlight(_) | GoalError::RevisionChanged { .. } | GoalError::TurnLimit { .. } => {
                Self::Conflict(message)
            }
            GoalError::EmptyContract
            | GoalError::InvalidContract(_)
            | GoalError::Unknown { .. }
            | GoalError::EvidenceRequired { .. }
            | GoalError::QuoteNotFound
            | GoalError::InvalidDecision(_) => Self::Invalid(message),
            GoalError::JudgeUnavailable | GoalError::SupervisorFault(_) | GoalError::Sql(_) | GoalError::Hub(_) => {
                Self::Storage(message)
            }
        }
    }
}

/// A revision accept/reject the store refused as invalid means the revision is missing or
/// already decided: the request raced the state, not a malformed request.
fn revision_refusal(error: ferryx_hub::goals::GoalError) -> SupervisorGoalError {
    match error {
        ferryx_hub::goals::GoalError::InvalidContract(message) => SupervisorGoalError::Conflict(message),
        other => other.into(),
    }
}

/// Turn limit of a new contract when the caller names none (the storage default).
const GOAL_DEFAULT_TURN_LIMIT: u32 = 20;

/// Shows or steers one lane's goal contract and returns the supervisor snapshot afterwards,
/// with a `goal` entry `{laneKey, goalContract}` for the lane the action named (present even
/// when the lane has ended and so left the snapshot's lane list). Every change tells the
/// Supervisor views to refetch.
pub async fn supervisor_goal(
    state: &RemoteGatewayState,
    action: crate::daemon::protocol::SupervisorGoalAction,
) -> Result<Value, SupervisorGoalError> {
    ensure_open().await;
    let Some((hub, _)) = supervisor_view() else {
        return Err(SupervisorGoalError::Unavailable);
    };
    let mutates = action.mutates();
    let (lane_key, changed) = apply_goal_action(&hub.pool, action).await?;
    if mutates {
        let mut payload = json!({ "laneKey": lane_key });
        if let (Some(payload), Value::Object(extra)) = (payload.as_object_mut(), changed) {
            payload.extend(extra);
        }
        crate::remote::server::agent_control_service::publish_supervisor_changed(state, payload);
    }
    let view = ferryx_hub::lanes::supervised::goal_view(&hub.pool, &lane_key)
        .await
        .map_err(|error| SupervisorGoalError::Storage(error.to_string()))?;
    let mut snapshot = supervisor_snapshot(state).await;
    if let Some(fields) = snapshot.as_object_mut() {
        fields.insert("goal".into(), json!({ "laneKey": lane_key, "goalContract": view }));
    }
    Ok(snapshot)
}

/// Capability a daemon advertises once it serves `DaemonRequest::SupervisorDispatch`.
pub const SUPERVISOR_DISPATCH_CAPABILITY: &str = "supervisorDispatchV1";

/// Why a supervisor dispatch request was refused: the admission's typed code (e.g.
/// `UNAUTHORIZED`, `SESSION_ALREADY_BOUND`, `REQUEST_CONFLICT`), or an unopened hub.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorDispatchError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("{message}")]
    Refused { code: &'static str, message: String },
}

impl SupervisorDispatchError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "SUPERVISOR_UNAVAILABLE",
            Self::Refused { code, .. } => code,
        }
    }
}

impl From<ferryx_hub::supervisor::admission::AdmissionError> for SupervisorDispatchError {
    fn from(error: ferryx_hub::supervisor::admission::AdmissionError) -> Self {
        Self::Refused { code: error.code(), message: error.to_string() }
    }
}

impl From<ferryx_hub::supervisor::SupervisorError> for SupervisorDispatchError {
    fn from(error: ferryx_hub::supervisor::SupervisorError) -> Self {
        Self::Refused { code: error.code(), message: error.to_string() }
    }
}

/// Owner work bound to a chosen pane (`submit`), or one goal's dispatch status (`status`),
/// on the daemon's own hub. Only the local daemon socket carries this request, so the sender
/// is any same-uid local process; it is admitted as the installation owner, as MCP
/// `supervisor.request` is. `status` only reads.
pub async fn supervisor_dispatch(
    state: &RemoteGatewayState,
    action: crate::daemon::protocol::SupervisorDispatchAction,
) -> Result<Value, SupervisorDispatchError> {
    ensure_open().await;
    let Some((hub, _)) = supervisor_view() else {
        return Err(SupervisorDispatchError::Unavailable);
    };
    let result = apply_dispatch_action(&hub.pool, action).await?;
    if let Some(goal_id) = result.pointer("/receipt/goal_id") {
        crate::remote::server::agent_control_service::publish_supervisor_changed(
            state,
            json!({ "goalId": goal_id }),
        );
    }
    Ok(result)
}

/// The store side of [`supervisor_dispatch`].
async fn apply_dispatch_action(
    pool: &ferryx_hub::goals::SqlitePool,
    action: crate::daemon::protocol::SupervisorDispatchAction,
) -> Result<Value, SupervisorDispatchError> {
    use crate::daemon::protocol::SupervisorDispatchAction as Action;
    use ferryx_hub::supervisor::{self as sv, admission};
    match action {
        Action::Submit { message_id, body, host_id, session_id, work } => {
            let actor = admission::ActorContext {
                principal: admission::installation_owner(pool).await?,
                source_adapter: sv::ChannelProvider::Cli,
                source_message_id: message_id,
                source_body: body,
                original_body: None,
                channel_binding_id: None,
                choices: admission::OwnerChoices { host_id, session_id, ..Default::default() },
            };
            let outcome = admission::submit_work(pool, &generation_runtime(), &actor, &work).await?;
            serde_json::to_value(&outcome).map_err(|error| SupervisorDispatchError::Refused {
                code: "INTERNAL",
                message: error.to_string(),
            })
        }
        Action::Status { goal_id } => {
            let goal = sv::goal_of(pool, &goal_id).await?.ok_or_else(|| SupervisorDispatchError::Refused {
                code: "NOT_FOUND",
                message: format!("goal not found: {goal_id}"),
            })?;
            let binding = sv::execution_binding_of(pool, &goal_id).await?;
            let dispatches = sv::dispatches_of(pool, &goal_id).await?;
            Ok(json!({
                "goal": {
                    "goalId": goal.goal_id,
                    "laneKey": goal.lane_key,
                    "runState": goal.run_state,
                    "stateDetail": goal.state_detail,
                    "revision": goal.revision,
                    "updatedAt": goal.updated_at,
                },
                "binding": binding.map(|binding| json!({
                    "kind": binding.kind,
                    "hostId": binding.host_id,
                    "providerSessionId": binding.provider_session_id,
                    "runId": binding.run_id,
                    "generation": binding.generation,
                })),
                "dispatches": dispatches.into_iter().map(|dispatch| json!({
                    "requestId": dispatch.request_id,
                    "ordinal": dispatch.ordinal,
                    "generation": dispatch.generation,
                    "state": dispatch.state,
                    "runId": dispatch.run_id,
                    "providerSessionId": dispatch.provider_session_id,
                    "uncertainCode": dispatch.uncertain_code,
                    "acceptedAt": dispatch.accepted_at,
                    "startedAt": dispatch.started_at,
                    "settledAt": dispatch.settled_at,
                    "uncertainAt": dispatch.uncertain_at,
                    "createdAt": dispatch.created_at,
                })).collect::<Vec<_>>(),
            }))
        }
    }
}

/// The store side of [`supervisor_goal`]: checks the lane, refuses a change to a lane the
/// supervisor owns, and applies the action. Returns the lane the action named and what the
/// action changed.
async fn apply_goal_action(
    pool: &ferryx_hub::goals::SqlitePool,
    action: crate::daemon::protocol::SupervisorGoalAction,
) -> Result<(String, Value), SupervisorGoalError> {
    use crate::daemon::protocol::SupervisorGoalAction as Action;
    use ferryx_hub::goals::{contract, revision, GoalMode, ProposalState};
    // A revision names its lane only through the store; it is fenced like the lane actions,
    // so a legacy revision proposed before an adoption is not applied after it.
    let revision_lane = match &action {
        Action::AcceptRevision { id } | Action::RejectRevision { id } => {
            revision::lane_of(pool, *id).await?
        }
        _ => None,
    };
    if let Some(lane_key) = action.lane_key().or(revision_lane.as_deref()) {
        if ferryx_hub::lanes::state::status_of(pool, lane_key)
            .await
            .map_err(|error| SupervisorGoalError::Storage(error.to_string()))?
            .is_none()
        {
            return Err(SupervisorGoalError::NotFound(format!("lane not found: {lane_key}")));
        }
        // A supervisor goal's lane changes only through the supervisor (which bumps the goal
        // revision), like `lane.drive`: the legacy set, mode, approve, discard and revision
        // paths are refused with SUPERVISOR_OWNED.
        ferryx_hub::supervisor::refuse_legacy_goal_action(pool, lane_key, action.mutates())
            .await
            .map_err(|error| match error {
                ferryx_hub::supervisor::SupervisorError::Sql(error) => SupervisorGoalError::Storage(error.to_string()),
                refused => SupervisorGoalError::Conflict(refused.to_string()),
            })?;
    }
    let changed = json!({});
    let lane_key: String = match action {
        Action::Show { lane_key } => lane_key,
        Action::Set { lane_key, requirements, mode, turn_limit } => {
            let existing = contract::contract_of(pool, &lane_key).await?;
            let mode = mode
                .or(existing.as_ref().map(|contract| contract.mode))
                .unwrap_or(GoalMode::Supervised);
            let turn_limit = turn_limit
                .or(existing.as_ref().map(|contract| contract.turn_limit))
                .unwrap_or(GOAL_DEFAULT_TURN_LIMIT);
            contract::set_contract(pool, &lane_key, &requirements, mode, turn_limit).await?;
            lane_key
        }
        Action::Mode { lane_key, mode } => {
            contract::set_mode(pool, &lane_key, mode).await?;
            lane_key
        }
        Action::Approve { lane_key } => {
            // The legacy goal loop that sent an approved proposal is gone: an unadopted legacy
            // lane is history, and only an adoption moves its work on. Nothing is sent.
            return Err(SupervisorGoalError::LegacyLaneHistorical(format!(
                "lane {lane_key} is under a legacy goal, which is history; adopt it to continue"
            )));
        }
        Action::Discard { lane_key } => {
            if contract::contract_of(pool, &lane_key).await?.is_none() {
                return Err(SupervisorGoalError::NotFound(format!("lane {lane_key} has no goal contract")));
            }
            let moved = contract::set_proposal_state(
                pool,
                &lane_key,
                ProposalState::Discarded,
                Some(&[ProposalState::AwaitingApproval]),
            )
            .await?;
            if !moved {
                return Err(SupervisorGoalError::Conflict(format!(
                    "lane {lane_key} has no proposal awaiting approval"
                )));
            }
            lane_key
        }
        Action::AcceptRevision { id } => revision::accept(pool, id).await.map_err(revision_refusal)?.lane_key,
        Action::RejectRevision { id } => {
            // Read before the reject, which returns nothing.
            let lane_key = revision::lane_of(pool, id).await?;
            revision::reject(pool, id).await.map_err(revision_refusal)?;
            lane_key.ok_or_else(|| SupervisorGoalError::Conflict(format!("no revision {id}")))?
        }
    };
    Ok((lane_key, changed))
}

/// Handover commit: this daemon keeps serving retained sessions but no longer owns the hub.
/// Slack, the cron scheduler and sockets, `:9119`, the watchers and the control listener end
/// here, before the successor's hub starts, so there is never a second Socket Mode connection
/// or a second scheduler. `hub_stopped` is left as it is: the successor reads it to decide
/// whether to open the hub.
pub fn retire_for_handover() {
    // The lease client is aborted with the other hub tasks, without a release: the handover
    // (plan todo 9) freezes the lease and hands it to the successor on commit.
    let boot = BOOT_TASKS.retire().unwrap_or(0);
    if let Some(aborted) = HUB_TASKS.retire().map(|aborted| aborted + boot) {
        tracing::info!(aborted, "hub stopped at handover commit; the successor owns Slack, cron, :9119 and control.sock");
    }
}

/// Opens the hub after the daemon has announced ready. Failures are returned to the caller,
/// which logs them and leaves the daemon up. A hub the owner stopped is parked: only the
/// control listener runs, and nothing else (login PATH, database, checkpoint publisher, lease
/// client) starts until `hub start` or a supervisor surface opens it (see [`ensure_open`]).
pub async fn start(server: Arc<DaemonServer>) -> Result<(), String> {
    if std::env::var("FERRYX_HUB").ok().as_deref() == Some("off") {
        return Ok(());
    }
    let config = HubConfig::load().map_err(|error| error.to_string())?;
    if let Some(dir) = crate::supervisor_checkpoint::checkpoint_dir() {
        let store = crate::supervisor_checkpoint::CheckpointStore::new(dir);
        let newest = tokio::task::spawn_blocking(move || store.newest()).await.ok().flatten();
        crate::supervisor_checkpoint::shared().set_local(newest);
    }
    // This daemon owns the hub from here; a later handover commit ends it again.
    server.handover_manager.on_commit(retire_for_handover);
    let database = hub_database(&config);
    // Read before a predecessor's hub is stopped below: that stop persists hub_stopped=1.
    let persisted_stop = stored_stop(&database).await;
    // A predecessor from before 2026.1022.7 keeps its hub through the drain. Stop it over
    // control.sock; its stop persists hub_stopped=1, so the value read above is put back.
    #[cfg(unix)]
    if ferryx_hub::lifecycle::preempt_foreign_hub(&ferryx_hub::control::control_socket(&home_dir()))
        .await
        .is_some()
        && !persisted_stop
    {
        restore_running(&database).await;
    }
    // A checkpoint import staged a database that replaces this one: its stop flag is read once
    // the open swapped it in, so such a boot opens the hub.
    let staged = match staged_database(&database) {
        Some(incoming) => tokio::fs::try_exists(&incoming).await.unwrap_or(false),
        None => false,
    };
    boot(HubInputs { server, config }, persisted_stop && !staged, boot_lease_facts, open_hub).await
}

/// The boot decision of [`start`]: park the hub (only the control listener) or open it through
/// `open`. Everything from publishing [`HUB_INPUTS`] to the end of the open runs under
/// [`HUB_TRANSITION`]: a supervisor surface that sees the hub parked meanwhile waits behind it
/// and then finds it open, so the hub is never opened twice (two publishers, two lease clients).
async fn boot<FF, FFut, O, OF>(inputs: HubInputs, stopped: bool, facts: FF, open: O) -> Result<(), String>
where
    FF: FnOnce() -> FFut,
    FFut: std::future::Future<Output = BootLeaseFacts>,
    O: FnOnce(Arc<DaemonServer>, HubConfig) -> OF,
    OF: std::future::Future<Output = Result<(), String>>,
{
    let _transition = HUB_TRANSITION.lock().await;
    slot_set(&HUB_INPUTS, Some(inputs.clone()));
    let forced_on = std::env::var("FERRYX_HUB").ok().as_deref() == Some("on");
    if !forced_on && stopped && !follows_holder(&facts().await) {
        // Only machines whose owner has not stopped the hub take part in auto-promotion.
        crate::supervisor_checkpoint::shared().set_hub_stopped(true);
        serve_control();
        tracing::info!("ferryx hub is parked until hub start (or FERRYX_HUB=on)");
        return Ok(());
    }
    note_open(open(inputs.server, inputs.config).await)
}

/// Opens the hub: the hub children's login PATH, the database, the checkpoint publisher, the
/// lease client with its followers, and the boot generation unless the owner stopped the hub.
/// Called under [`HUB_TRANSITION`], at daemon start or when a parked hub is needed.
async fn open_hub(server: Arc<DaemonServer>, config: HubConfig) -> Result<(), String> {
    // launchd gives the daemon a minimal PATH; resolve the login-shell PATH once so inbox
    // watchers, cron scripts, and every other hub child find imsg, zele, bun, and friends.
    if let Err(error) = tokio::task::spawn_blocking(ferryx_hub::child_env::init).await {
        tracing::warn!(%error, "hub child PATH was not resolved at start");
    }
    #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
    let profiles = ferryx_hub::chat::router::ProfileRouter::new(config.profile_routes.clone());
    #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
    let meta_session_id = config.meta_session_id.clone().unwrap_or_else(|| "meta".into());
    let bridge = Arc::new(DaemonBridge::new(
        DaemonClient::new(),
        Some(Arc::clone(server.remote_state())),
    ));
    let hub = Hub::open(config.clone(), bridge.clone()).await.map_err(|error| error.to_string())?;
    // Stored replies, the supervisor pane and the owner-directive refresh are side effects of
    // a running hub: they happen in `open_generation`, on the lease holder only.
    if let Err(error) = ferryx_hub::lanes::kibitzer::ensure_schema(&hub.pool).await {
        tracing::warn!(%error, "kibitzer schema was not created");
    }
    // Fail closed: a fresh or unreadable hub database does not open Slack next to omo.
    let forced_on = std::env::var("FERRYX_HUB").ok().as_deref() == Some("on");
    let persisted_stop = ferryx_hub::control::is_stopped(&hub.pool).await.unwrap_or(true);
    let stopped = !forced_on && persisted_stop;
    // Only machines whose owner has not stopped the hub take part in auto-promotion.
    crate::supervisor_checkpoint::shared().set_hub_stopped(persisted_stop);
    // A move reaches the holder over the paired encrypted channel; the publisher checkpoints
    // while this machine holds the lease and pulls the holder's checkpoint while it stands by.
    crate::supervisor_move::install_hosts(server.paired_hosts().clone());
    BOOT_TASKS.track(&spawn_checkpoint_publisher());
    let remote = Arc::clone(server.remote_state());
    let handover = Arc::clone(&server.handover_manager);
    let facts = boot_lease_facts().await;
    let followers = start_booted(
        HubLaunch {
            server,
            config,
            hub,
            bridge,
            #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
            profiles,
            #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
            meta_session_id,
            effects: Arc::new(DaemonEffects),
        },
        stopped,
        facts,
        // Subscribed before the relay is read, so a relay published from here on binds the client.
        RELAY_PUBLISHED.subscribe(),
        move || remote.relay_client.read().clone(),
        move |relay: crate::remote::relay_client::RelayClient, wanted, carried| {
            let handover_manager = Arc::clone(&handover);
            async move {
                let (gate, task) = spawn_lease_client(relay, wanted, handover_manager, carried).await;
                BOOT_TASKS.track(&task);
                (gate, task)
            }
        },
        |_running, _launch| serve_control(),
    )
    .await;
    for task in &followers {
        BOOT_TASKS.track(task);
    }
    Ok(())
}

/// [`start_opened`] with the pending lease `facts` call for: an enrolled (or
/// capability-latched) machine never opens a generation unleased while the relay client is
/// still being restored, nor when its gateway mode is not Relay.
async fn start_booted<C, R, B, Fut, S>(
    launch: HubLaunch,
    stopped: bool,
    facts: BootLeaseFacts,
    relay_published: tokio::sync::watch::Receiver<u64>,
    relay: R,
    bind: B,
    serve: S,
) -> [tokio::task::JoinHandle<()>; 2]
where
    C: Send + 'static,
    R: FnMut() -> Option<C> + Send + 'static,
    B: FnMut(C, tokio::sync::watch::Sender<bool>, Option<crate::daemon::supervisor_lease_client::LiveGrant>) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)> + Send + 'static,
    S: FnOnce(Arc<tokio::sync::Mutex<Option<Generation>>>, HubLaunch) + Send,
{
    let pending = boot_pending_lease(facts, Arc::clone(launch.server.remote_state()));
    start_opened(launch, stopped, relay_published, relay, bind, pending, serve).await
}

/// The rest of [`start`] once the hub is open: the supervisor lease decides which of the
/// owner's machines runs the hub, so the lease client over `relay()` binds (through `bind`)
/// and is installed before the boot generation, which runs only on the holder. Without a
/// relay client an account-less install runs unleased until one is published (see
/// `follow_relay`); a machine that needs the lease (`pending`: enrolled or capability latched)
/// holds standby, or provisional per the boot rule, until then. `serve` answers control.sock
/// for the running slot. Returns the lease and relay followers.
async fn start_opened<C, R, B, Fut, S>(
    launch: HubLaunch,
    stopped: bool,
    relay_published: tokio::sync::watch::Receiver<u64>,
    mut relay: R,
    mut bind: B,
    pending: Option<Arc<PendingLease>>,
    serve: S,
) -> [tokio::task::JoinHandle<()>; 2]
where
    C: Send + 'static,
    R: FnMut() -> Option<C> + Send + 'static,
    B: FnMut(C, tokio::sync::watch::Sender<bool>, Option<crate::daemon::supervisor_lease_client::LiveGrant>) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)> + Send + 'static,
    S: FnOnce(Arc<tokio::sync::Mutex<Option<Generation>>>, HubLaunch) + Send,
{
    let (wanted, lease_decisions) = tokio::sync::watch::channel(false);
    let bound = match (relay(), pending) {
        (Some(client), _) => Some(bind(client, wanted.clone(), None).await),
        (None, Some(pending)) => {
            // Enrolled or capability-latched: never a generation unleased. Standby (or
            // Provisional once the boot wait passed, per the provisional rule) until a relay
            // client is published; `follow_relay` then aborts the wait and binds the client.
            let gate: Arc<dyn LeaseGate> = pending.clone();
            install_holder_gate(Some(Arc::clone(&gate)));
            let wait = tokio::spawn(provisional_after_boot_wait(pending, wanted.clone()));
            Some((gate, wait))
        }
        (None, None) => {
            // Account-less install: unleased (fence 0) until a relay is published.
            install_holder_gate(None);
            None
        }
    };
    // Autonomy first: the panel sources, the rule store and the engine's session tools exist
    // before any generation (or the engine) can use them.
    panel_autonomy::install(&launch).await;
    let lease = bound.as_ref().map(|(gate, _)| Arc::clone(gate));
    set_lease_gate(lease.clone());
    let standby = lease.as_ref().is_some_and(|lease| !lease.allows_hub());
    let running = boot_hub(&launch, stopped, lease.as_deref()).await;
    let follower = tokio::spawn(follow_lease(lease_decisions, Arc::clone(&running), promote_generation));
    let bind_wanted = wanted.clone();
    let relays = tokio::spawn(follow_relay(
        relay_published,
        relay,
        move |client: C, carried| bind(client, bind_wanted.clone(), carried),
        bound,
        wanted,
    ));
    serve(running, launch);
    if standby {
        tracing::info!("ferryx hub is on standby: another machine holds the supervisor lease");
    } else if stopped {
        tracing::info!("ferryx hub stayed stopped until hub start (or FERRYX_HUB=on)");
    } else {
        tracing::info!("ferryx hub is up");
    }
    [follower, relays]
}

#[derive(Clone)]
struct HubLaunch {
    server: Arc<DaemonServer>,
    config: HubConfig,
    hub: Arc<Hub>,
    bridge: Arc<DaemonBridge>,
    #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
    profiles: ferryx_hub::chat::router::ProfileRouter,
    #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
    meta_session_id: String,
    /// Stored replies, the supervisor pane and the generation's tasks.
    effects: Arc<dyn GenerationEffects>,
}

/// Whether the hub HTTP listener is bound, for `hub status`. The guard clears it when the
/// listener task ends or is aborted by `hub stop`.
static HTTP_BOUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct HttpBound;

impl HttpBound {
    fn mark() -> Self {
        HTTP_BOUND.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for HttpBound {
    fn drop(&mut self) {
        HTTP_BOUND.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(unix)]
fn live_hub(
    running: bool,
    config: &HubConfig,
    lease: ferryx_hub::control::LiveLease,
    telegram_setup: &TelegramSetup,
) -> ferryx_hub::control::LiveHub {
    ferryx_hub::control::LiveHub {
        running,
        http_addr: config.tracker_addr.clone().unwrap_or_else(|| "127.0.0.1:9119".into()),
        http_bound: running && HTTP_BOUND.load(std::sync::atomic::Ordering::SeqCst),
        #[cfg(feature = "hub-slack")]
        slack_configured: ferryx_hub::chat::slack::app_token().is_some(),
        #[cfg(feature = "hub-slack")]
        slack: Some(ferryx_hub::chat::slack::socket_mode_status()),
        #[cfg(not(feature = "hub-slack"))]
        slack_configured: false,
        #[cfg(not(feature = "hub-slack"))]
        slack: None,
        #[cfg(feature = "hub-discord")]
        discord_configured: ferryx_hub::chat::discord::active_bot_token().is_some(),
        #[cfg(not(feature = "hub-discord"))]
        discord_configured: false,
        telegram_configured: cfg!(feature = "hub-telegram") && telegram_setup.token,
        telegram_owner: telegram_setup.owner.is_some(),
        #[cfg(feature = "hub-telegram")]
        telegram: Some(ferryx_hub::chat::telegram::connector_status()),
        #[cfg(not(feature = "hub-telegram"))]
        telegram: None,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        lease: Some(lease),
    }
}

struct Generation {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    mhc_supervisor: Option<ferryx_hub::meta::mhc_supervisor::MhcSupervisor>,
    /// This generation's supervisor state ([`ferryx_hub::supervisor::SupervisorRuntime`]):
    /// every task above acts in it, and none of it reaches the next generation.
    supervisor: Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    /// The process-wide transports this generation installed, cleared at its end only while
    /// they are still the installed ones.
    installed: Installed,
}

/// See [`Generation::installed`].
#[derive(Default)]
struct Installed {
    paired: Option<Arc<dyn ferryx_hub::paired_lane::PairedLaneHost>>,
    fence_gate: Option<Arc<ferryx_hub::supervisor::fence_gate::FenceGate>>,
}

hub_slot! {
    /// The running generation's supervisor runtime, for the requests served outside its tasks
    /// (the desktop, the phone and control.sock); see [`generation_runtime`].
    SUPERVISOR_RUNTIME: Arc<ferryx_hub::supervisor::SupervisorRuntime>
}

/// The supervisor runtime a request served outside the generation's tasks writes through: the
/// running generation's, so its writes wake that generation's dispatcher and scheduler and
/// reach its views. With no generation running, one nothing listens to: the write is durable
/// and the next generation's start-up scan and rescans read it.
fn generation_runtime() -> Arc<ferryx_hub::supervisor::SupervisorRuntime> {
    slot_get(&SUPERVISOR_RUNTIME).unwrap_or_else(ferryx_hub::supervisor::SupervisorRuntime::current)
}

impl Generation {
    /// Aborts the generation's tasks and waits for them to end, so a following start
    /// reconciles only after the predecessor dispatcher stopped. On every platform: a setup
    /// restart, a lease stand-down and `hub stop` end the generation before the next starts.
    /// Once its tasks ended, what it installed for the process goes with it: the paired-lane
    /// transport, the dispatcher's fence gate and its supervisor runtime as the requests' one.
    async fn end(self) {
        if let Some(mhc) = &self.mhc_supervisor {
            mhc.begin_stop();
        }
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks {
            let _ = task.await;
        }
        // Only what this generation installed: a generation started while this one was
        // still ending (a lease promotion) keeps its own transport and fence gate.
        if let Some(paired) = &self.installed.paired {
            ferryx_hub::paired_lane::clear_if(paired);
        }
        if let Some(mine) = &self.installed.fence_gate {
            if slot_get(&FENCE_GATE).is_some_and(|current| Arc::ptr_eq(&current, mine)) {
                slot_set(&FENCE_GATE, None);
            }
        }
        if slot_get(&SUPERVISOR_RUNTIME).is_some_and(|current| current.id() == self.supervisor.id()) {
            slot_set(&SUPERVISOR_RUNTIME, None);
        }
        ferryx_hub::supervisor::SupervisorRuntime::clear_current(self.supervisor.id());
        if let Some(mhc) = self.mhc_supervisor {
            if tokio::time::timeout(
                std::time::Duration::from_secs(2),
                mhc.stop_engine(),
            )
            .await
            .is_err()
            {
                tracing::warn!(
                    "mhc supervisor engine did not finish stopping within 2s during generation teardown"
                );
            }
        }
    }
}

/// The supervisor's dispatcher for this hub generation. It drains committed ready intents at
/// start (the startup drain), then on every in-process admission wake and on a bounded rescan
/// that picks up admissions committed by `ferryx-cli mcp`. Only this daemon transmits: the
/// MCP process has no observer and only admits. `idle` is the observer loop's ledger of idle
/// readings, read after each committed start.
fn spawn_supervisor_dispatcher(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    idle: Arc<ferryx_hub::supervisor::receipts::IdleLedger>,
    mut converted: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    // Each generation is one holder term: its fence reaches every daemon before a dispatch.
    let fence_gate = crate::agent_control::fence::dispatcher_fence_gate(
        launch.bridge.client.clone(),
        launch.bridge.gateway.clone(),
    );
    slot_set(&FENCE_GATE, Some(Arc::clone(&fence_gate)));
    let dispatcher = ferryx_hub::supervisor::dispatcher::Dispatcher::new(
        launch.hub.pool.clone(),
        Arc::clone(supervisor),
        launch.bridge.clone(),
        launch.bridge.clone(),
        ferryx_hub::agent_control::LOCAL_HOST_ID,
    )
    .with_idle_ledger(idle)
    .with_fence_gate(fence_gate)
    .with_resource_probe(Arc::new(lane_launch::DaemonResourceProbe {
        gateway: launch.bridge.gateway.clone(),
    }));
    // Lanes on a paired host are launched, checked and overseen through that host.
    ferryx_hub::paired_lane::install(Arc::new(paired_lane::PairedLanes(launch.bridge.clone())));
    let wake = supervisor.dispatch_wake();
    tokio::spawn(async move {
        // Not before the generation's startup conversion finished (bounded by its drain). A
        // conversion task that ended without a word (the generation is stopping) frees it too.
        let _ = converted.wait_for(|done| *done).await;
        dispatcher.run(wake).await;
    })
}

/// Settles the supervisor PTY run bound to a local pane from an idle reading of it. Noted in
/// `idle` first: a run whose start commits after this reading finds it there.
fn settle_pty_run(
    pool: &ferryx_hub::goals::SqlitePool,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    idle: &ferryx_hub::supervisor::receipts::IdleLedger,
    instance: &str,
    observation: &crate::agent_control::events::AgentObservation,
) {
    idle.note_idle(&observation.session_id, instance, observation.sequence);
    let pool = pool.clone();
    let supervisor = Arc::clone(supervisor);
    let session_id = observation.session_id.clone();
    let instance = instance.to_owned();
    let sequence = observation.sequence;
    tokio::spawn(async move {
        use ferryx_hub::supervisor::receipts::{record_pty_settle_across_restart, PtySettle};
        // A run that started under an earlier daemon is ended by an idle reading of this one.
        match record_pty_settle_across_restart(
            &pool,
            &supervisor,
            ferryx_hub::agent_control::LOCAL_HOST_ID,
            &session_id,
            &instance,
            sequence,
        )
        .await
        {
            Ok(PtySettle::Settled(dispatch))
                if !dispatch
                    .run_id
                    .as_deref()
                    .is_some_and(|run| run.contains(&format!(":{instance}:"))) =>
            {
                tracing::info!(request_id = %dispatch.request_id, "a supervisor run started under an earlier daemon was settled by this daemon's idle reading");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, session_id = %session_id, "a supervisor run settle was not recorded");
            }
        }
    });
}

/// The supervisor's wake scheduler for this hub generation: dependency, settle, deadline,
/// owner and report wakes, decided by durable state checks before any judgment, so no model
/// runs while a goal waits. It recovers pending wakes and the state-event cursor at start.
fn spawn_supervisor_wakes(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
) -> tokio::task::JoinHandle<()> {
    let pool = launch.hub.pool.clone();
    // Settled runs are verified from their durable receipts: the deterministic state moves,
    // then the contract's assessment and blind convergence check on fresh evidence.
    // The pool is given explicitly: alerts (and with them the judge's default pool) are
    // installed later in this generation, and without a pool the configured supervisor
    // budget is not enforced and no judge_calls rows are written.
    let judge = std::sync::Arc::new(
        ferryx_hub::judge::Judge::from_config(ferryx_hub::judge::typesafe_from_env())
            .with_pool(pool.clone()),
    );
    let driver = ferryx_hub::supervisor::completion::CompletionDriver::new(
        pool.clone(),
        Arc::clone(supervisor),
        judge,
        launch.bridge.clone(),
        ferryx_hub::agent_control::LOCAL_HOST_ID,
    );
    let handler = std::sync::Arc::new(ferryx_hub::supervisor::completion::CompletionHandler::new(
        pool.clone(),
        driver,
    ));
    let scheduler = ferryx_hub::supervisor::wakes::WakeScheduler::new(pool, Arc::clone(supervisor), handler);
    tokio::spawn(scheduler.run(supervisor.wake_signal()))
}

/// Settles every done claim when its objection window closes, whether or not the lane has a
/// supervisor goal: it sleeps until the earliest `claim_objection_until` and is woken by a claim.
fn spawn_claim_due_driver(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
) -> tokio::task::JoinHandle<()> {
    let stopper: std::sync::Arc<dyn ferryx_hub::lanes::settle_stop::SessionStopper> =
        std::sync::Arc::new(ferryx_hub::lanes::settle_stop::AgentControlStopper(
            launch.bridge.clone(),
        ));
    let driver = ferryx_hub::lanes::settle_driver::DueDriver::new(
        launch.hub.pool.clone(),
        Arc::clone(supervisor),
        Some(stopper),
    );
    tokio::spawn(driver.run(supervisor.due_signal()))
}

/// Re-arms the owner answer obligations a stop left open: every `owner_answer_obligations` row
/// still unanswered and inside its reminder window gets its holding-line timer again, with a
/// notifier for its own adapter, so an owner whose answer was cut off by a restart is told the
/// hub is still on it instead of being silently dropped. Runs as this generation's task, so a
/// stand-down ends the timers with the generation.
fn spawn_supervisor_obligation_recovery(launch: &HubLaunch) -> tokio::task::JoinHandle<()> {
    let pool = launch.hub.pool.clone();
    tokio::spawn(async move {
        match rearm_owner_obligations(&pool).await {
            Ok(mut timers) => {
                if !timers.is_empty() {
                    tracing::info!(rearmed = timers.len(), "pending owner answer obligations were re-armed");
                }
                // Own the timers until they finish: ending this task drops the set and aborts them.
                while timers.join_next().await.is_some() {}
            }
            Err(error) => tracing::warn!(%error, "pending owner answer obligations were not re-armed"),
        }
    })
}

/// [`spawn_supervisor_obligation_recovery`] without the generation task, so the start-up re-arm
/// is exercisable against a real pool: returns the set owning every re-armed timer.
async fn rearm_owner_obligations(
    pool: &ferryx_hub::goals::SqlitePool,
) -> ferryx_hub::error::Result<tokio::task::JoinSet<()>> {
    // Every surface's holding and progress lines go back where the request came from: a Slack
    // thread, a Discord channel, a Telegram chat, or the shared app transcript.
    let notifier: std::sync::Arc<dyn ferryx_hub::supervisor::obligations::ObligationNotifier> =
        std::sync::Arc::new(ferryx_hub::supervisor::obligations::OwnerChatNotifier(pool.clone()));
    ferryx_hub::supervisor::obligations::reconstruct_pending_obligations(pool, notifier).await
}

/// The supervisor's recovery scheduler for this hub generation: it watches the fleet for
/// upstream errors, quota stops and stalls. Without an installed autonomy service there is
/// nothing to run. The scheduler reads the owner's persisted pause itself, through the
/// decision gate, on every tick.
fn spawn_supervisor_recovery(_launch: &HubLaunch) -> tokio::task::JoinHandle<()> {
    let scheduler = panel_autonomy::recovery();
    tokio::spawn(async move {
        let Some(scheduler) = scheduler else {
            return;
        };
        scheduler.run(std::time::Duration::from_secs(15)).await;
    })
}

/// How long a hub generation's startup conversion waits for legacy turns still running in their
/// panes before it marks them `uncertain` ([`ferryx_hub::supervisor::cutover::convert_at_startup`]).
const LEGACY_TURN_DRAIN: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// What one agent observation settles. An idle reading without a pending prompt ends the
/// supervisor run on that pane (`pty_run`): the supervisor's completion path grades it once.
/// An idle reading after a working one also ends the legacy turn that may still run there
/// (`legacy_turn`), which is only cleared, never graded. `worked` holds the panes seen working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Settles {
    pty_run: bool,
    legacy_turn: bool,
}

fn settles_of(
    worked: &mut std::collections::HashSet<String>,
    observation: &crate::agent_control::events::AgentObservation,
) -> Settles {
    let idle = matches!(observation.state, AgentControlState::Idle) && observation.prompt_id.is_none();
    if matches!(observation.state, AgentControlState::Working | AgentControlState::Blocked) {
        worked.insert(observation.session_id.clone());
    }
    Settles {
        pty_run: idle,
        legacy_turn: idle && worked.remove(&observation.session_id),
    }
}

/// Clears the legacy turn of a pane that settled and wakes a waiting startup conversion. Once
/// the generation's conversion finished no legacy turn can be running (it waited for each one
/// or marked it `uncertain`, and nothing sends a new one), so `converted` skips the write.
fn settle_legacy_turn(
    pool: &ferryx_hub::goals::SqlitePool,
    converted: &tokio::sync::watch::Receiver<bool>,
    session_id: String,
) {
    if *converted.borrow() {
        return;
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        if let Err(error) = ferryx_hub::supervisor::cutover::settle_legacy_turn(&pool, &session_id).await {
            tracing::warn!(%error, session_id = %session_id, "a settled legacy turn was not cleared");
        }
    });
}

/// The settles of the latest reading of every pane: at generation start (readings published
/// while no generation listened) and after the observer lagged (readings it dropped). A pane
/// working or blocked now is remembered in `worked`, so its next idle reading ends its turn. A
/// pane idle now, without a pending prompt, settles its supervisor run (`settle_run`) and
/// whatever legacy turn was sent to it: no code sends a legacy turn any more, so an idle pane's
/// legacy turn has ended, whether it ended before this generation or while readings were lost.
/// The legacy clears are awaited, so a waiting startup conversion sees them before it rereads.
async fn sweep_latest(
    pool: &ferryx_hub::goals::SqlitePool,
    worked: &mut std::collections::HashSet<String>,
    converted: &tokio::sync::watch::Receiver<bool>,
    readings: impl IntoIterator<Item = crate::agent_control::events::AgentObservation>,
    mut settle_run: impl FnMut(&crate::agent_control::events::AgentObservation),
) {
    for latest in readings {
        if matches!(latest.state, AgentControlState::Working | AgentControlState::Blocked) {
            worked.insert(latest.session_id.clone());
            continue;
        }
        if !matches!(latest.state, AgentControlState::Idle) || latest.prompt_id.is_some() {
            continue;
        }
        worked.remove(&latest.session_id);
        settle_run(&latest);
        if *converted.borrow() {
            continue;
        }
        if let Err(error) = ferryx_hub::supervisor::cutover::settle_legacy_turn(pool, &latest.session_id).await {
            tracing::warn!(%error, session_id = %latest.session_id, "a settled legacy turn was not cleared");
        }
    }
}

/// Lane oversight, the one silence system of every supervised lane (dispatched or handed
/// over): reminders at 10 and 20 quiet minutes while the agent is idle, one stall alert at 40,
/// the stuck rule and ceiling holds, for lanes whose backend has typed agent events and can be
/// held. Quiet is measured from the last new evidence a worker reported through `lane_report`.
fn spawn_lane_oversight(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
) -> tokio::task::JoinHandle<()> {
    let control: Arc<dyn ferryx_hub::agent_control::AgentControl> = launch.bridge.clone();
    tokio::spawn(ferryx_hub::lanes::oversight::serve(
        launch.hub.pool.clone(),
        Arc::clone(supervisor),
        control,
    ))
}

/// Forwards the generation's goal-change announcements ([`ferryx_hub::supervisor::changes`]) to
/// the desktop and phone Supervisor views as `supervisor_changed {goalId}`, so a goal the
/// dispatcher, a worker receipt or the wake scheduler moved is refetched without an owner
/// action. A lagged forwarder sends one `{lagged: true}` change: the views refetch everything.
fn spawn_supervisor_change_forwarder(
    launch: &HubLaunch,
    supervisor: &ferryx_hub::supervisor::SupervisorRuntime,
) -> tokio::task::JoinHandle<()> {
    use tokio::sync::broadcast::error::RecvError;
    let state = Arc::clone(launch.server.remote_state());
    let mut changes = supervisor.changes().subscribe();
    tokio::spawn(async move {
        loop {
            let payload = match changes.recv().await {
                Ok(goal_id) => json!({ "goalId": goal_id }),
                Err(RecvError::Lagged(_)) => json!({ "lagged": true }),
                Err(RecvError::Closed) => break,
            };
            crate::remote::server::agent_control_service::publish_supervisor_changed(&state, payload);
        }
    })
}

async fn spawn_generation(launch: &HubLaunch) -> Generation {
    // This generation's supervisor state: every task below acts in it, its bridge fences and
    // re-checks sends with it, and it ends with them (`Generation::end`).
    let supervisor = ferryx_hub::supervisor::SupervisorRuntime::new();
    let launch = &HubLaunch {
        bridge: Arc::new(launch.bridge.for_generation(&supervisor, launch.hub.pool.clone())),
        ..launch.clone()
    };
    slot_set(&SUPERVISOR_RUNTIME, Some(Arc::clone(&supervisor)));
    ferryx_hub::supervisor::SupervisorRuntime::install_current(&supervisor);
    let mut tasks = Vec::new();
    #[cfg(feature = "hub-discord")]
    {
        let control: std::sync::Arc<dyn ferryx_hub::agent_control::AgentControl> =
            launch.bridge.clone();
        ferryx_hub::voice_session::install(std::sync::Arc::new(
            ferryx_hub::voice_session::VoiceTurnContext {
                pool: launch.hub.pool.clone(),
                profiles: launch.profiles.clone(),
                meta_session_id: launch.meta_session_id.clone(),
                control,
            },
        ));
    }
    let mut events = launch.server.remote_state().agent_events.subscribe();
    let watch_bus = Arc::clone(&launch.server.remote_state().agent_events);
    let instance = watch_bus.instance().to_owned();
    let idle = Arc::new(ferryx_hub::supervisor::receipts::IdleLedger::default());
    let watch_idle = Arc::clone(&idle);
    let watch_hub = Arc::clone(&launch.hub);
    let watch_bridge = launch.bridge.clone();
    let watch_server = Arc::clone(&launch.server);
    let watch_supervisor = Arc::clone(&supervisor);
    // The omo session poller reports omo panes (by omo session id, on every host), so the pane
    // observer leaves them to it instead of sending a second notice under the pane id.
    let omo_polled = ferryx_hub::sessions::omo_poll::enabled();
    tasks.push(tokio::spawn(ferryx_hub::sessions::omo_poll::run(Arc::clone(&launch.hub))));
    // The generation's one-shot conversion from the legacy intake. `converted` turns true once it
    // finished; the dispatcher waits for it, and the observer stops clearing legacy turns then.
    let (conversion_done, converted) = tokio::sync::watch::channel(false);
    let watch_converted = converted.clone();
    tasks.push(tokio::spawn(async move {
        let mut agents = std::collections::HashMap::new();
        let mut runs = std::collections::HashMap::new();
        let mut worked = std::collections::HashSet::new();
        // Subscribed above, before this sweep: an idle reading that ended a supervisor run or a
        // legacy turn while no hub generation was listening (a hub stop and start under a
        // running daemon) still settles it, and a pane already working is remembered. A reading
        // published after the subscription is also seen by the loop; a second settle is a no-op.
        sweep_latest(&watch_hub.pool, &mut worked, &watch_converted, watch_bus.snapshot(), |latest| {
            settle_pty_run(&watch_hub.pool, &watch_supervisor, &watch_idle, &instance, latest);
        })
        .await;
        loop {
            match events.recv().await {
                Ok(observation) => {
                    let settles = settles_of(&mut worked, &observation);
                    if settles.pty_run {
                        // The idle reading after a supervisor run's start reading settles it.
                        settle_pty_run(&watch_hub.pool, &watch_supervisor, &watch_idle, &instance, &observation);
                    }
                    if settles.legacy_turn {
                        settle_legacy_turn(&watch_hub.pool, &watch_converted, observation.session_id.clone());
                    }
                    panel_autonomy::observed(watch_server.remote_state(), &observation);
                    let run = state_run(&mut runs, &observation);
                    if let Err(error) = on_agent_event(&watch_hub, watch_bridge.as_ref(), &mut agents, omo_polled, run, observation).await {
                        tracing::debug!(%error, "hub observer event was not applied");
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // Readings were dropped, maybe an idle one that ends a run or a legacy turn:
                    // settle against the latest reading of every pane instead.
                    sweep_latest(&watch_hub.pool, &mut worked, &watch_converted, watch_bus.snapshot(), |latest| {
                        settle_pty_run(&watch_hub.pool, &watch_supervisor, &watch_idle, &instance, latest);
                    })
                    .await;
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }));
    // Started after the observer above, which clears each legacy turn still running in a pane
    // when that pane settles and so ends the conversion's wait (bounded by LEGACY_TURN_DRAIN).
    // No worker is dispatched until it finished: a new worker never shares a cwd with a legacy
    // turn the conversion is still waiting for.
    let conversion_pool = launch.hub.pool.clone();
    tasks.push(tokio::spawn(async move {
        if let Err(error) =
            ferryx_hub::supervisor::cutover::convert_at_startup(&conversion_pool, LEGACY_TURN_DRAIN).await
        {
            tracing::warn!(%error, "the legacy intake conversion did not finish; the next hub start retries it");
        }
        conversion_done.send_replace(true);
    }));
    tasks.push(spawn_supervisor_dispatcher(launch, &supervisor, idle, converted));
    let installed = Installed {
        paired: ferryx_hub::paired_lane::installed_host(),
        fence_gate: slot_get(&FENCE_GATE),
    };
    tasks.push(spawn_supervisor_change_forwarder(launch, &supervisor));
    tasks.push(launch.server.remote_state().spawn_goal_report_push(&supervisor));
    tasks.push(spawn_supervisor_wakes(launch, &supervisor));
    tasks.push(spawn_claim_due_driver(launch, &supervisor));
    tasks.push(spawn_supervisor_recovery(launch));
    tasks.push(spawn_lane_oversight(launch, &supervisor));
    tasks.push(spawn_supervisor_obligation_recovery(launch));
    let addr = launch.config.tracker_addr.clone().unwrap_or_else(|| "127.0.0.1:9119".into());
    let router = ferryx_hub::http::router(launch.hub.pool.clone(), ferryx_hub::http::web_root());
    tasks.push(tokio::spawn(async move {
        // A draining predecessor may still hold the port; keep trying until it lets go.
        let listener = ferryx_hub::lifecycle::bind_tcp_with_retry(&addr, Default::default()).await;
        let _bound = HttpBound::mark();
        tracing::info!(%addr, "hub http listening");
        if let Err(error) = axum::serve(listener, router).await {
            tracing::warn!(%error, "hub http stopped");
        }
    }));
    // Each Slack turn owns a short-lived mhc stdio RPC child. There is no shared
    // app-server, token file, readiness probe, or supervisor restart loop.
    #[cfg(feature = "hub-slack")]
    if !launch.config.supervisor_pane
        && !matches!(
            ferryx_hub::hub_env::var("FERRYX_HUB_SLACK_TURNS").ok().as_deref().map(str::trim),
            Some("0" | "off" | "false" | "no")
        )
    {
        let owner = launch.config.owner_slack_id.clone();
        // mhc_bin and from_env read the hub env file, and from_env creates the Slack workspace
        // root: off the async runtime threads.
        let armed = tokio::task::spawn_blocking(move || {
            let binary = ferryx_hub::meta::supervisor::mhc_bin();
            let config = ferryx_hub::chat::slack_turn::SlackTurnConfig::from_env(&binary, owner.as_deref());
            (binary, config)
        })
        .await;
        match armed {
            Ok((binary, config)) => {
                tracing::info!(
                    binary = %binary,
                    workspace = config.omo.workspace.is_some(),
                    idle_secs = config.omo.idle_timeout.as_secs(),
                    total_secs = config.omo.total_timeout.as_secs(),
                    "slack turn path is armed (mhc RPC)"
                );
                ferryx_hub::chat::slack_turn::install(config);
            }
            Err(error) => tracing::warn!(%error, "the slack turn config was not read; slack turns stay off"),
        }
        // omo's startup sweep: claims a restart left pending are never re-run.
        match ferryx_hub::chat::report_claims::recover_stale(&launch.hub.pool).await {
            Ok(0) => {}
            Ok(swept) => tracing::info!(swept, "stale report claims marked unmeasurable"),
            Err(error) => tracing::warn!(%error, "stale report claims were not swept"),
        }
        // omo's missed-message backfill: answer what arrived while the hub was down, then
        // reconcile every few minutes. It reads with the bot token; Socket Mode is untouched.
        if let Some(config) = ferryx_hub::chat::slack_turn::installed() {
            if ferryx_hub::chat::slack::app_token().is_some() {
                // After a takeover the backfill waits out the old holder's lease like the socket.
                tasks.push(spawn_after_takeover(ferryx_hub::chat::slack_backfill::run_forever(
                    config,
                    launch.hub.pool.clone(),
                )));
            }
        }
    }
    // The retained mhc supervisor engine: one owned `mhc --mode rpc --multi-session` stdio host
    // in `<data>/mhc-supervisor` with role-scoped sessions. Off unless FERRYX_HUB_MHC_SUPERVISOR
    // in the hub env file turns it on. Hub generations share the one process-wide instance;
    // each generation supervises it (launch, owned-exit watch, 5s..300s relaunch backoff).
    // Aborting the generation's tasks (hub stop, handover retirement) closes the engine's stdin
    // and kills it after a short grace; the next generation's supervise call re-enables it.
    // Upgrade path: an installation that resolves no mhc installs the pinned runtime once in
    // the background.
    tasks.push(tokio::spawn(setup::ensure_runtime_on_start(launch.hub.pool.clone())));
    // from_env reads the hub env file: off the async runtime threads.
    let mhc_config = match tokio::task::spawn_blocking(ferryx_hub::meta::mhc_profile::MhcProfileConfig::from_env).await {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(%error, "the mhc supervisor engine config was not read");
            None
        }
    };
    let mhc_supervisor = mhc_config.map(|config| {
        ferryx_hub::meta::mhc_supervisor::install_with(|| {
            let data_dir = ferryx_hub::meta::supervisor::state_dir_from_home()
                .unwrap_or_else(|| std::path::PathBuf::from(".ferryx/hub"));
            ferryx_hub::meta::mhc_supervisor::MhcSupervisor::new(
                ferryx_hub::meta::mhc_profile::MhcProfile::new(&data_dir, config),
                std::sync::Arc::new(ferryx_hub::meta::mhc_supervisor::ProcessLauncher::new()),
            )
        })
    });
    if let Some(runtime) = &mhc_supervisor {
        tracing::info!(cwd = %runtime.profile().cwd().display(), "mhc supervisor engine is configured");
        // Every engine call (decision, convergence, conversation, ingest) is recorded with its
        // cause and usage in this hub's `supervisor_model_calls`.
        // Each conversation scope has exactly one work-tool handler, registered with the router:
        // the app conversation (`AppWorkTools`, independent of Slack), the hub's own events in the
        // system scope (`SystemWorkTools`), the owner's Telegram and Discord chats
        // (`TelegramWorkTools`), and Slack owner conversations (the Slack handler, which acts only
        // for the authenticated Slack turn in flight). A scope with no handler is refused.
        use ferryx_hub::meta::mhc_supervisor::{WorkScopeKind, WorkToolRouter};
        let sessions = panel_autonomy::session_tools();
        let mut work_tools =
            ferryx_hub::supervisor::app_work::AppWorkTools::new(launch.hub.pool.clone(), Arc::clone(&supervisor));
        let mut system_tools =
            ferryx_hub::supervisor::system_work::SystemWorkTools::new(launch.hub.pool.clone(), Arc::clone(&supervisor));
        if let Some(sessions) = &sessions {
            work_tools = work_tools.with_sessions(sessions.clone());
            system_tools = system_tools.with_sessions(sessions.clone());
        }
        let mut router = WorkToolRouter::default();
        router.register(WorkScopeKind::App, std::sync::Arc::new(work_tools));
        router.register(WorkScopeKind::System, std::sync::Arc::new(system_tools));
        #[cfg(any(feature = "hub-telegram", feature = "hub-discord"))]
        {
            let mut chats =
                ferryx_hub::chat::telegram::TelegramWorkTools::new(launch.hub.pool.clone(), Arc::clone(&supervisor));
            if let Some(sessions) = &sessions {
                chats = chats.with_sessions(sessions.clone());
            }
            let chats = std::sync::Arc::new(chats);
            #[cfg(feature = "hub-telegram")]
            router.register(WorkScopeKind::Telegram, chats.clone());
            #[cfg(feature = "hub-discord")]
            router.register(WorkScopeKind::Discord, chats);
        }
        #[cfg(feature = "hub-slack")]
        {
            let mut slack =
                ferryx_hub::chat::slack_supervisor::SlackWorkTools::new(launch.hub.pool.clone(), Arc::clone(&supervisor));
            if let Some(sessions) = sessions {
                slack = slack.with_sessions(sessions);
            }
            router.register(WorkScopeKind::Slack, std::sync::Arc::new(slack));
        }
        runtime.set_work_handler(std::sync::Arc::new(router), Arc::clone(&supervisor));
        // Bound with no await since the engine was configured, and before any connector of
        // this generation starts: a turn always takes this generation's runtime.
        runtime.set_usage_sink(launch.hub.pool.clone(), Arc::clone(&supervisor)).await;
        // What keeps the lead awake: an open lane, an open owner question, a waking message
        // nobody consumed. With nothing outstanding the lead sleeps after five idle minutes and
        // the next message relaunches it into the same sessions.
        runtime.set_lead_activity(std::sync::Arc::new(
            ferryx_hub::meta::mhc_supervisor::SqliteLeadActivity::new(launch.hub.pool.clone()),
        ));
        tasks.push(tokio::spawn(runtime.clone().supervise()));
        // Owner memory seeding runs as this generation's task: only on
        // the lease holder, and a stand-down ends them with the generation.
        tasks.push(tokio::spawn(setup::auto_setup(
            runtime.clone(),
            launch.hub.pool.clone(),
            Arc::clone(launch.server.remote_state()),
            home_dir(),
        )));
        // The owner's agent memory (~/.omo/memory) is read on every Ready and hourly while
        // Ready, as this generation's task.
        let (engine, pool) = (runtime.clone(), launch.hub.pool.clone());
        tasks.push(tokio::spawn(async move {
            omo_memory::on_ready_and_hourly(engine.subscribe_health(), move || {
                let (engine, pool) = (engine.clone(), pool.clone());
                async move { omo_memory::pass_if_wanted(&engine, &pool, home_dir()).await }
            })
            .await;
        }));
    }
    #[cfg(unix)]
    {
        let home = home_dir();
        for path in ferryx_hub::schedule::native_socket_paths(&home) {
            let pool = launch.hub.pool.clone();
            tasks.push(tokio::spawn(ferryx_hub::lifecycle::serve_native_socket_with_retry(
                path,
                pool,
                Default::default(),
            )));
        }
    }
    let cron_pool = launch.hub.pool.clone();
    tasks.push(tokio::spawn(async move {
        loop {
            match ferryx_hub::schedule::drive_due_now(&cron_pool).await {
                Ok(deliveries) => {
                    for item in deliveries {
                        let error = post_cron_delivery(&item).await;
                        if let Err(error) = ferryx_hub::schedule::remember_delivery(
                            &cron_pool,
                            &item.job_id,
                            error.as_deref(),
                        )
                        .await
                        {
                            tracing::warn!(%error, job_id = %item.job_id, "cron delivery was not recorded");
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "cron drive failed"),
            }
            let wait = ferryx_hub::schedule::next_wait_now(&cron_pool)
                .await
                .unwrap_or(std::time::Duration::from_secs(60 * 60));
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = ferryx_hub::schedule::scheduler_wake().notified() => {}
            }
        }
    }));
    #[cfg(feature = "hub-slack")]
    if ferryx_hub::chat::slack::app_token().is_some() {
        let owner = launch.config.owner_slack_id.clone().unwrap_or_default();
        let slack_bridge = launch.bridge.clone();
        let slack_profiles = launch.profiles.clone();
        let slack_meta = launch.meta_session_id.clone();
        let slack_pool = launch.hub.pool.clone();
        // Two sockets never overlap: a new holder opens Slack only after the previous holder's
        // lease deadline (+5s) passed on this machine's monotonic clock.
        tasks.push(spawn_after_takeover(async move {
            let owner_for_frames = owner.clone();
            if let Err(error) = ferryx_hub::chat::slack::connect_socket_mode(move |text| {
                let bridge = slack_bridge.clone();
                let profiles = slack_profiles.clone();
                let meta = slack_meta.clone();
                let owner = owner_for_frames.clone();
                let pool = slack_pool.clone();
                async move {
                    if let Err(error) = ferryx_hub::chat::slack::apply_frame_with(&text, &owner, &meta, &profiles, bridge.as_ref(), Some(&pool), ferryx_hub::hub_env::var("SLACK_BOT_USER_ID").ok().as_deref()).await {
                        tracing::warn!(%error, "slack frame was not applied");
                    }
                }
            })
            .await
            {
                tracing::warn!(%error, "slack socket mode stopped");
            }
        }));
    }
    #[cfg(feature = "hub-discord")]
    if ferryx_hub::chat::discord::bot_token().is_some() && !ferryx_hub::chat::discord::enabled() {
        tracing::info!("discord is off (set FERRYX_HUB_DISCORD=1 to enable it)");
    }
    #[cfg(feature = "hub-discord")]
    if ferryx_hub::chat::discord::active_bot_token().is_some() {
        let discord_owner = launch
            .config
            .owner_discord_id
            .clone()
            .unwrap_or_default();
        let discord_bridge = launch.bridge.clone();
        let discord_profiles = launch.profiles.clone();
        let discord_meta = launch.meta_session_id.clone();
        let discord_pool = launch.hub.pool.clone();
        tasks.push(spawn_discord_gateway(async move {
            if let Err(error) = ferryx_hub::chat::discord::connect_gateway(move |frame| {
                let bridge = discord_bridge.clone();
                let profiles = discord_profiles.clone();
                let meta = discord_meta.clone();
                let pool = discord_pool.clone();
                let owner = discord_owner.clone();
                async move {
                    if let Ok(ferryx_hub::chat::discord::DiscordDispatch::Inbound(inbound)) =
                        ferryx_hub::chat::discord::handle_dispatch(&frame)
                    {
                        if let Err(error) =
                            ferryx_hub::inbox_watch::note_gateway(&pool, &inbound, &owner).await
                        {
                            tracing::warn!(%error, "discord message was not recorded for the inbox");
                        }
                    }
                    if let Err(error) = ferryx_hub::chat::discord::apply_dispatch(&pool, &frame, &meta, &owner, &profiles, bridge.as_ref()).await {
                        tracing::warn!(%error, "discord frame was not applied");
                    }
                }
            })
            .await
            {
                tracing::warn!(%error, "discord gateway stopped");
            }
        }));
    }
    #[cfg(feature = "hub-telegram")]
    if let Some(telegram) =
        telegram_connector(launch, &telegram_setup(launch.config.owner_telegram_id.clone()).await)
    {
        tasks.push(spawn_telegram_poller(telegram.serve()));
    }
    if ferryx_hub::inbox_watch::inbox_enabled() {
        // The inbox reads mail from this daemon's mail backend.
        ferryx_hub::inbox_mail::install(Box::new(crate::daemon::mail_service::HubMailSource));
        let inbox_pool = launch.hub.pool.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(error) = ferryx_hub::inbox_watch::spawn(inbox_pool).await {
                tracing::warn!(%error, "inbox watchers stopped");
            }
        }));
    }
    // omo-gateway's lead is the owner's Slack DM session, not a lane name: action-loop items,
    // owner alerts and cron problems queued for "meta" were never delivered.
    // There is no built-in owner: without one (HubConfig::load logged the config error) the
    // owner DM cannot be found or opened, so the lead is OMON_LANE_DEFAULT_LEAD or the fallback.
    let lead_fallback = launch
        .config
        .meta_session_id
        .clone()
        .unwrap_or_else(|| "meta".into());
    // The lead is the owner DM on the home platform: a Discord owner DMs by user id exactly as a
    // Slack owner does, and passing the Slack id on a Discord hub would address nobody.
    let home_platform = ferryx_hub::config::home_platform(launch.config.home_platform.as_deref());
    let lead_owner = match home_platform {
        "discord" => launch.config.owner_discord_id.clone(),
        "telegram" => launch.config.owner_telegram_id.clone(),
        _ => launch.config.owner_slack_id.clone(),
    }
    .filter(|owner| !owner.trim().is_empty())
    .unwrap_or_default();
    // A Telegram hub has no Slack DM to find: its lead is the owner's private chat, so lane
    // events and system-turn reports are queued as Telegram rows the connector posts.
    let lead_fallback = if home_platform == "telegram" && !lead_owner.is_empty() {
        launch.hub.owner_session().storage_key()
    } else {
        lead_fallback
    };
    if ferryx_hub::autonomy::action_loop_enabled() {
        let action_pool = launch.hub.pool.clone();
        let (owner, fallback) = (lead_owner.clone(), lead_fallback.clone());
        tasks.push(tokio::spawn(async move {
            let lead = ferryx_hub::lanes::lead::resolve(&action_pool, &owner, &fallback).await;
            if let Err(error) = ferryx_hub::autonomy::serve(action_pool, lead).await {
                tracing::warn!(%error, "action loop stopped");
            }
        }));
    }
    // The kibitzer reviews open items on its own clock and files a wake as a digest topic;
    // evaluate() enforces arming, spacing, the daily cap and quiet hours, so a tick is cheap
    // when nothing is due.
    {
        let pool = launch.hub.pool.clone();
        let (owner, fallback) = (lead_owner.clone(), lead_fallback.clone());
        let binary = ferryx_hub::meta::supervisor::mhc_bin();
        let kibitzer_mhc = mhc_supervisor.clone();
        tasks.push(tokio::spawn(async move {
            let lead = ferryx_hub::lanes::lead::resolve(&pool, &owner, &fallback).await;
            if let Err(error) = ferryx_hub::lanes::kibitzer::ensure_lead(&pool, &lead).await {
                tracing::warn!(%error, %lead, "kibitzer lead was not registered");
            }
            // With the mhc supervisor configured it is the only model; there is no fallback.
            let model: std::sync::Arc<dyn ferryx_hub::lanes::kibitzer::ModelTurn> = match kibitzer_mhc {
                Some(runtime) => std::sync::Arc::new(runtime.model()),
                None => std::sync::Arc::new(ferryx_hub::meta::backend::RpcModel::new(binary)),
            };
            loop {
                match ferryx_hub::lanes::kibitzer::evaluate(&pool, &lead, model.as_ref()).await {
                    Ok(true) => tracing::info!(%lead, "kibitzer filed a digest topic"),
                    Ok(false) => {}
                    Err(error) => tracing::warn!(%error, %lead, "kibitzer evaluation failed"),
                }
                tokio::time::sleep(std::time::Duration::from_secs(5 * 60)).await;
            }
        }));
    }
    // Lane events run as model turns only in the supervisor engine with its work tools, whatever
    // chat platform is configured. Without an engine (a hub without `FERRYX_HUB_MHC_SUPERVISOR`)
    // they go to the owner through the report gate as received: no other model answers them,
    // and none is stranded.
    {
        let pool = launch.hub.pool.clone();
        let (owner, fallback) = (lead_owner.clone(), lead_fallback.clone());
        let engine = mhc_supervisor.clone();
        let relay_supervisor = Arc::clone(&supervisor);
        tasks.push(tokio::spawn(async move {
            let lead = ferryx_hub::lanes::lead::resolve(&pool, &owner, &fallback).await;
            match engine {
                Some(engine) => ferryx_hub::supervisor::system_work::serve(pool, engine, lead).await,
                None => ferryx_hub::supervisor::system_work::serve_without_engine(pool, relay_supervisor, lead).await,
            }
        }));
    }
    // The Slack side of delivery: commitment and report-lesson sweeps and the Slack outbox.
    #[cfg(feature = "hub-slack")]
    if ferryx_hub::chat::slack_turn::installed().is_some() {
        let pool = launch.hub.pool.clone();
        let (owner, fallback) = (lead_owner, lead_fallback);
        tasks.push(tokio::spawn(async move {
            let lead = ferryx_hub::lanes::lead::resolve(&pool, &owner, &fallback).await;
            ferryx_hub::chat::slack_turn::serve_slack_delivery(pool, lead).await;
        }));
    }
    tasks.push(tokio::spawn(ferryx_hub::owner_alert::serve_delivery(
        launch.hub.pool.clone(),
        launch.hub.owner_session().storage_key(),
    )));
    // The owner's secretary: reminders, watches, scheduled jobs, the morning brief and the away
    // digest, reading the calendars connected with `ferryx-cli calendar connect`.
    {
        let pool = launch.hub.pool.clone();
        let secretary_supervisor = Arc::clone(&supervisor);
        let home = launch.hub.owner_session().storage_key();
        let phraser = mhc_supervisor.as_ref().map(|runtime| {
            Arc::new(ferryx_hub::secretary::brief::ModelPhraser(Arc::new(runtime.model())))
                as Arc<dyn ferryx_hub::secretary::brief::BriefPhraser>
        });
        tasks.push(tokio::spawn(async move {
            match crate::ipc::run_blocking(|| Ok(crate::cli::calendar::open_registry())).await {
                Ok(Ok(registry)) => ferryx_hub::secretary::install(ferryx_hub::secretary::Deps {
                    calendar: Some(Arc::new(registry)),
                    phraser,
                    ..ferryx_hub::secretary::Deps::default()
                }),
                Ok(Err(error)) => {
                    tracing::warn!(%error, "calendar registry was not opened; the secretary runs without calendars");
                    ferryx_hub::secretary::install(ferryx_hub::secretary::Deps {
                        phraser,
                        ..ferryx_hub::secretary::Deps::default()
                    });
                }
                Err(error) => tracing::warn!(%error, "calendar registry open did not run"),
            }
            ferryx_hub::secretary::runner::serve(pool, secretary_supervisor, Some(home)).await;
        }));
    }
    tasks.push(tokio::spawn(ferryx_hub::retention::serve(launch.hub.pool.clone())));
    // T7: hourly supervisor measurement rollup (see docs/supervisor/measurements.md).
    tasks.push(tokio::spawn(ferryx_hub::supervisor::measurements::serve(
        launch.hub.pool.clone(),
    )));
    tasks.push(tokio::spawn(ferryx_hub::inbox_cards::approval::run_age_sweep(
        launch.hub.pool.clone(),
    )));
    // `/api/agent/sessions` lists and drives panes through the hub's control.
    ferryx_hub::sessions::live::install(launch.bridge.clone());
    // The pull-request lane: refreshed every minute with the owner's gh sign-in, published as
    // `panel.prs` and served by `GET supervisor/prs`. Only the lease holder's generation runs it.
    {
        let state = Arc::clone(launch.server.remote_state());
        tasks.push(tokio::spawn(ferryx_hub::supervisor::pr_lane::serve(
            launch.hub.pool.clone(),
            move || live_session_branches(Arc::clone(&state)),
            publish_panel_prs,
        )));
    }
    // T7's lane pull-request projection, and the sweep that settles on it (T6). Both halves are one
    // task on purpose: a merge observed here settles the row in the same pass, in the right order.
    // The `gh` read is `GhPrSource`, which reuses the module's one read-only `pr view` argv on a
    // blocking worker. Aborting this generation's tasks (lease loss, handover, `hub stop`) is what
    // stops it; the loop owns no restart policy of its own.
    tasks.push(tokio::spawn(ferryx_hub::lane_pr_sync::serve(
        launch.hub.pool.clone(),
        Arc::new(crate::ipc::github_pr::GhPrSource),
        ferryx_hub::lane_pr_sync::SYNC_EVERY,
        publish_panel_lanes,
    )));
    // The judge records its calls and breakers in the hub store; breakers never message the owner.
    ferryx_hub::judge::install_pool(launch.hub.pool.clone());
    // omo's Full Disk Access owner DM, once per hub binary.
    {
        let pool = launch.hub.pool.clone();
        let owner = launch.hub.owner_session().storage_key();
        tasks.push(tokio::spawn(async move {
            let denied = crate::permissions::check_full_disk_access()
                == crate::permissions::PermissionStatus::Denied;
            let identity = std::env::current_exe()
                .and_then(std::fs::metadata)
                .map(|meta| {
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |since| since.as_secs());
                    format!("{}:{modified}", meta.len())
                })
                .unwrap_or_default();
            let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
                return;
            };
            let marker = home.join(".ferryx").join("hub").join("fda-dm-marker");
            if let Err(error) = ferryx_hub::owner_alert::alert_missing_full_disk_access(
                &pool, &owner, denied, &marker, &identity,
            )
            .await
            {
                tracing::warn!(%error, "full disk access alert failed");
            }
        }));
    }
    // omo's cron triage and auto-fix: queued cron problems go to the remediator. A job that
    // needs the owner is told in the owner DM; a verified fix is reported in the home channel.
    tasks.push(tokio::spawn(ferryx_hub::cron_remediate::serve(
        launch.hub.pool.clone(),
        Arc::clone(&supervisor),
        Some(launch.hub.owner_session().storage_key()),
        Some(launch.hub.home_session().storage_key()),
    )));
    for task in &tasks {
        HUB_TASKS.track(task);
    }
    Generation {
        tasks,
        mhc_supervisor,
        supervisor,
        installed,
    }
}

async fn post_cron_delivery(item: &ferryx_hub::schedule::DueDelivery) -> Option<String> {
    let mut errors = Vec::new();
    for target in &item.targets {
        let posted = match target.platform.as_str() {
            "slack" => post_slack_delivery(&target.chat_id, target.thread_id.as_deref(), &item.text).await,
            "discord" => post_discord_delivery(&target.chat_id, &item.text).await,
            other => Err(ferryx_hub::HubError::message(format!(
                "unconfigured delivery transport: {other}"
            ))),
        };
        match posted {
            Ok(true) => {}
            Ok(false) => errors.push(format!(
                "unconfigured delivery transport: {}",
                target.platform
            )),
            Err(error) => errors.push(error.to_string()),
        }
    }
    if errors.is_empty() {
        if let Some(ack) = &item.ack {
            if let Err(error) = ferryx_hub::schedule::run_ack(ack).await {
                return Some(error.to_string());
            }
        }
        None
    } else {
        Some(errors.join("; "))
    }
}

async fn post_slack_delivery(channel: &str, thread: Option<&str>, text: &str) -> ferryx_hub::Result<bool> {
    #[cfg(feature = "hub-slack")]
    {
        return ferryx_hub::chat::slack::deliver(channel, thread, text).await;
    }
    #[cfg(not(feature = "hub-slack"))]
    {
        let _ = (channel, thread, text);
        Ok(false)
    }
}

async fn post_discord_delivery(channel: &str, text: &str) -> ferryx_hub::Result<bool> {
    #[cfg(feature = "hub-discord")]
    {
        return ferryx_hub::chat::discord::deliver(channel, text).await;
    }
    #[cfg(not(feature = "hub-discord"))]
    {
        let _ = (channel, text);
        Ok(false)
    }
}

fn home_dir() -> std::path::PathBuf {
    ferryx_hub::hub_env::home().unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Whether this daemon's hub control listener was started; it runs once and outlives a parked hub.
#[cfg(unix)]
static CONTROL_SERVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Serves `control.sock` for the hub, open or parked: `hub start` opens a parked hub first.
/// Started once per daemon; a handover commit aborts it with the other hub tasks.
fn serve_control() {
    #[cfg(unix)]
    {
        if CONTROL_SERVED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let path = ferryx_hub::control::control_socket(&home_dir());
        let control = tokio::spawn(async move {
            let mut backoff = ferryx_hub::lifecycle::BindBackoff::default();
            let listener = loop {
                match ferryx_hub::lifecycle::bind_control_socket(&path).await {
                    Ok(listener) => break listener,
                    Err(error) => {
                        tracing::warn!(%error, "hub control socket was not bound; retrying");
                        tokio::time::sleep(backoff.step()).await;
                    }
                }
            };
            tracing::info!(path = %path.display(), "hub control socket listening");
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        tracing::warn!(%error, "hub control accept failed");
                        continue;
                    }
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
                    let mut reader = tokio::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.is_err() {
                        return;
                    }
                    let parsed = ferryx_hub::control::parse_control(&line);
                    // Holder-only ops are refused on a standby before anything runs.
                    let reply = match parsed.as_ref().ok().and_then(standby_control_refusal) {
                        Some(refusal) => format!("{refusal}\n"),
                        None => control_reply(parsed).await,
                    };
                    let mut stream = reader.into_inner();
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        HUB_TASKS.track(&control);
    }
}

/// The reply to a control line that names no known op.
#[cfg(unix)]
const CONTROL_USAGE: &str =
    "{\"status\":\"failed\",\"error\":\"expected stop, start, status, approve_rerun, report, report_status, report_mutate, or report_adopt\"}\n";

/// The answer to one control line. A parked hub answers `stop` (it is stopped) and `status`
/// without opening; every other op opens it first.
#[cfg(unix)]
async fn control_reply(
    parsed: Result<ferryx_hub::control::ControlOp, ferryx_hub::error::HubError>,
) -> String {
    if hub_parked() {
        match &parsed {
            Ok(ferryx_hub::control::ControlOp::Stop) => return "{\"status\":\"ok\",\"op\":\"stop\"}\n".to_owned(),
            Ok(ferryx_hub::control::ControlOp::Status) => return format!("{}\n", parked_status().await),
            Ok(_) => ensure_open_now().await,
            Err(_) => return CONTROL_USAGE.to_owned(),
        }
    }
    // A promotion may have reopened the hub on an imported database since the last line.
    let (Some((_, running)), Some(launch)) = (supervisor_view(), supervisor_launch()) else {
        return "{\"status\":\"failed\",\"error\":\"the hub is not open in this daemon\"}\n".to_owned();
    };
    let reply = match parsed {
        Ok(ferryx_hub::control::ControlOp::Stop) => {
            let persisted = ferryx_hub::control::mark_stopped(&launch.hub.pool).await;
            if persisted.is_ok() {
                crate::supervisor_checkpoint::shared().set_hub_stopped(true);
            }
            let previous = running.lock().await.take();
            if let Some(generation) = previous {
                generation.end().await;
            }
            // A holder's clean stop hands the supervisor on: the final
            // checkpoint first (the release records it), then the lease.
            let holder = lease_handle().filter(|handle| handle.current_fence() != 0 && handle.is_holder_now());
            if let (Ok(()), Some(handle)) = (&persisted, holder) {
                crate::supervisor_checkpoint::publish_then_release(
                    || publish_checkpoint(&launch),
                    || async move { handle.release().await.is_some_and(|role| !role.runs_hub()) },
                )
                .await;
            }
            match persisted {
                Ok(()) => {
                    // A stopped hub parks again: nothing but this listener stays open.
                    park().await;
                    "{\"status\":\"ok\",\"op\":\"stop\"}\n"
                }
                Err(error) => {
                    tracing::warn!(%error, "hub stop was not persisted");
                    "{\"status\":\"failed\",\"error\":\"hub stop was not persisted\"}\n"
                }
            }
        }
        Ok(ferryx_hub::control::ControlOp::Start) if HUB_TASKS.is_retired() => {
            "{\"status\":\"failed\",\"error\":\"this daemon handed the hub over to its successor\"}\n"
        }
        Ok(ferryx_hub::control::ControlOp::Start) => match start_generation(&running, &launch).await {
            Ok(_) => "{\"status\":\"ok\",\"op\":\"start\"}\n",
            Err(HubStartError::HandedOver) => {
                "{\"status\":\"failed\",\"error\":\"this daemon handed the hub over to its successor\"}\n"
            }
            Err(error @ HubStartError::Standby { .. }) => {
                return format!("{}\n", standby_reply(&error));
            }
            Err(_) => "{\"status\":\"failed\",\"error\":\"hub start was not persisted\"}\n",
        },
        Ok(ferryx_hub::control::ControlOp::Status) => {
            let running_now = running.lock().await.is_some();
            let lease = live_lease(Some(&launch.hub.pool)).await;
            let telegram = telegram_setup(launch.config.owner_telegram_id.clone()).await;
            let report = ferryx_hub::control::status_report(
                &launch.hub.pool,
                &live_hub(running_now, &launch.config, lease, &telegram),
            )
            .await;
            let report = with_holder_pairing(report, holder_pairing_state(), holder_pairing_reason());
            return format!("{report}\n");
        }
        Ok(ferryx_hub::control::ControlOp::ApproveRerun(problem)) => {
            return ferryx_hub::control::approve_rerun_reply(problem).await;
        }
        Ok(ferryx_hub::control::ControlOp::ReportStatus(id)) => {
            let reply = ferryx_hub::control::report_status_reply(&launch.hub.pool, id).await;
            return format!("{reply}\n");
        }
        Ok(op @ (ferryx_hub::control::ControlOp::ReportAdopt(_)
        | ferryx_hub::control::ControlOp::ReportMutate(_)
        | ferryx_hub::control::ControlOp::Report(_))) => {
            let reply = report_control_reply(&launch, &op).await.unwrap_or(Value::Null);
            return format!("{reply}\n");
        }
        Err(_) => CONTROL_USAGE,
    };
    reply.to_owned()
}

/// `hub status` of a parked hub: the persisted state read on a connection closed again at
/// once (a fresh install's empty state when there is no database), with no hub tasks running.
#[cfg(unix)]
async fn parked_status() -> Value {
    let config = slot_get(&HUB_INPUTS).map(|inputs| inputs.config).unwrap_or_default();
    let pool = match existing_pool(&hub_database(&config)).await {
        Some(pool) => pool,
        None => match ferryx_hub::storage::memory().await {
            Ok(pool) => pool,
            Err(error) => return json!({ "status": "failed", "error": format!("hub status was not read: {error}") }),
        },
    };
    let lease = live_lease(Some(&pool)).await;
    let telegram = telegram_setup(config.owner_telegram_id.clone()).await;
    let report = ferryx_hub::control::status_report(&pool, &live_hub(false, &config, lease, &telegram)).await;
    ferryx_hub::storage::close_fully(&pool).await;
    with_holder_pairing(report, holder_pairing_state(), holder_pairing_reason())
}

/// Sequence of the first observation in this session's current state run. A blocked pane
/// re-observed while its screen redraws is the same run, so its notice keeps one dedupe key;
/// each new run (a new turn, a new block) gets a new key.
fn state_run(
    runs: &mut std::collections::HashMap<String, (AgentControlState, Option<String>, u64)>,
    observation: &crate::agent_control::events::AgentObservation,
) -> u64 {
    let current = (observation.state, observation.prompt_id.clone(), observation.sequence);
    let entry = runs
        .entry(observation.session_id.clone())
        .or_insert_with(|| current.clone());
    if entry.0 != current.0 || entry.1 != current.1 {
        *entry = current;
    }
    entry.2
}

/// The pending prompt of an `agents.read` result as a card the owner notice can carry.
fn approval_card(session_id: &str, read: &Value) -> Option<ferryx_hub::sessions::watch::ApprovalCard> {
    let pending = read.pointer("/session/pending")?;
    let prompt_id = pending.get("id").and_then(Value::as_str)?.to_owned();
    let screen_revision = read.pointer("/session/screenRevision").and_then(Value::as_str)?.to_owned();
    let options: Vec<String> = pending
        .get("options")
        .and_then(Value::as_array)?
        .iter()
        .map(|option| option.get("label").and_then(Value::as_str).unwrap_or("").to_owned())
        .collect();
    (!options.is_empty() && pending.get("multiSelect").and_then(Value::as_bool) != Some(true)).then(|| {
        ferryx_hub::sessions::watch::ApprovalCard { session_id: session_id.to_owned(), prompt_id, screen_revision, options }
    })
}

fn last_screen_context(text: &str) -> Option<String> {
    let mut lines = text
        .lines()
        .rev()
        .filter_map(|line| {
            let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
            (!line.is_empty()).then_some(line)
        })
        .take(3)
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return None;
    }
    lines.reverse();
    let joined = lines.join(" / ");
    Some(joined.chars().take(200).collect())
}

/// Turns one pane observation into owner notices. The hub never types into the pane here: a
/// question or approval waits for the owner, who answers from the notice card or the terminal.
async fn on_agent_event(
    hub: &Arc<Hub>,
    control: &DaemonBridge,
    agents: &mut std::collections::HashMap<String, String>,
    omo_polled: bool,
    run: u64,
    observation: crate::agent_control::events::AgentObservation,
) -> Result<(), HubError> {
    let session_id = observation.session_id.clone();
    let mut question = None;
    let mut blocked_context = None;
    let mut approval = None;
    let mut name = None;
    let wants_owner = observation.prompt_id.is_some() || matches!(observation.state, AgentControlState::Blocked);
    if wants_owner {
        if let Ok(value) = control.execute(None, AgentOp::Read { session_id: session_id.clone() }).await {
            if let Some(agent) = value.pointer("/session/agent").and_then(Value::as_str) {
                agents.insert(session_id.clone(), agent.to_owned());
            }
            name = value
                .pointer("/session/cwd")
                .and_then(Value::as_str)
                .and_then(|cwd| std::path::Path::new(cwd).file_name())
                .map(|base| base.to_string_lossy().into_owned());
            let pending_question = value
                .pointer("/session/pending/question")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    value
                        .pointer("/session/pending/title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                });
            let reason = value
                .pointer("/session/reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            question = pending_question.or(reason);
            approval = approval_card(&session_id, &value);
            // A blocked pane with no structured prompt still has the text it waits on: the
            // last screen lines are what the owner has to answer. It rides along as context
            // rather than as the question, so the notice keeps its stable dedupe key.
            if question.is_none() {
                blocked_context = value
                    .pointer("/session/screen/text")
                    .and_then(Value::as_str)
                    .and_then(last_screen_context);
            }
        }
    }
    if omo_polled && agents.get(&session_id).map(String::as_str) == Some("omo") {
        return Ok(());
    }
    let target = format!("local:{session_id}");
    let watched = ferryx_hub::sessions::watch::Watcher::is_watched(&hub.pool, &target).await?;
    let shown = ferryx_hub::sessions::watch::short_id(&session_id).to_owned();
    let blocked = matches!(observation.state, AgentControlState::Blocked);
    let obs = Observation {
        target: target.clone(),
        machine: "local".into(),
        session_id: session_id.clone(),
        name: name.map_or(shown.clone(), |base| format!("{base} {shown}")),
        message_count: run,
        streaming: matches!(observation.state, AgentControlState::Working),
        blocking_question: blocked && question.is_none(),
        question,
        last_assistant: blocked_context.unwrap_or_default(),
        watched,
        machine_failed: false,
        failed: observation.kind.as_deref().is_some_and(|kind| {
            let kind = kind.to_ascii_lowercase();
            kind.contains("fail") || kind.contains("error") || kind.contains("crash")
        }),
        approval,
    };
    hub.ingest(&obs).await?;
    Ok(())
}

/// Forwards every writing `supervisor.request` (submit, adopt, a message with work, goal
/// control, memory) from `ferryx-cli mcp` to the daemon's `SupervisorRequestV1`, where the
/// peer check sees this MCP process: run from inside a Ferryx pane it is refused `FORBIDDEN`,
/// exactly like the CLI. Bounded by the CLI's goal timeout; a daemon that does not answer in
/// time is `SUPERVISOR_UNAVAILABLE` (the request may still commit; a replay with the same
/// `requestId` returns its result).
struct DaemonOwnerRoute;

#[async_trait]
impl ferryx_hub::mcp::OwnerRoute for DaemonOwnerRoute {
    async fn forward(
        &self,
        envelope: Value,
    ) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
        forward_to_daemon(envelope, true).await
    }
}

/// Sends one supervisor request envelope to this machine's daemon (`SupervisorRequestV1` as
/// the owner's CLI, `mcp` when `ferryx-cli mcp` forwards it), under the daemon's pane peer
/// check. On standby the daemon forwards it to the holder.
async fn forward_to_daemon(
    envelope: Value,
    mcp: bool,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    {
        use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
        use ferryx_hub::supervisor::request::RequestFailure;
        let request = DaemonRequest::SupervisorRequestV1 {
            envelope,
            cli: true,
            mcp,
        };
        let exchange = crate::cli::supervisor_goal::exchange_once(
            SUPERVISOR_REQUEST_CAPABILITY,
            request,
            true,
        );
        let Ok(answer) =
            tokio::time::timeout(crate::cli::supervisor_goal::GOAL_CLI_TIMEOUT, exchange).await
        else {
            return Err(RequestFailure::new(
                "SUPERVISOR_UNAVAILABLE",
                "the daemon did not answer the supervisor request in time",
            ));
        };
        match answer {
            Ok(DaemonResponse::SupervisorRequestV1Ok { receipt }) => Ok(receipt),
            Ok(DaemonResponse::Error { code, message, .. }) => Err(RequestFailure::new(
                code.as_deref().unwrap_or("INTERNAL"),
                message,
            )),
            Ok(other) => Err(RequestFailure::new(
                "INTERNAL",
                format!("unexpected daemon response: {other:?}"),
            )),
            Err((value, _)) => Err(RequestFailure::new(
                value["code"].as_str().unwrap_or("SUPERVISOR_UNAVAILABLE"),
                value["message"]
                    .as_str()
                    .unwrap_or("the daemon could not be reached")
                    .to_owned(),
            )),
        }
    }
}

/// `ferryx-cli mcp` — a stdio MCP server over this machine's daemon.
pub fn run_mcp() -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("ferryx mcp: {error}");
            return 1;
        }
    };
    runtime.block_on(async {
        let bridge = Arc::new(DaemonBridge::new(DaemonClient::new(), None));
        let config = HubConfig::load().unwrap_or_default();
        // The same database the daemon's hub opened: the config file path wins, then
        // FERRYX_HUB_DB, then the default.
        let path = config.database_path.clone().unwrap_or_else(ferryx_hub::hub::default_database_path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // On standby the hub database is not this machine's to serve: supervisor reads and
        // writes are refused with the holder, and the file is never opened (an empty
        // in-memory store backs the agent tools only). The role is re-read while serving.
        // The lease file read is blocking: off the runtime thread; a failed read fails closed.
        let lease_configured = tokio::task::spawn_blocking(mcp_lease_configured).await.unwrap_or(true);
        let standby = mcp_refusal(ask_daemon_role().await.as_ref(), lease_configured);
        let started_on_standby = standby.is_some();
        let opened = if standby.is_some() {
            ferryx_hub::storage::memory().await
        } else {
            // A plain open: only the daemon's hub open swaps in a staged checkpoint import.
            // This process runs beside the daemon, whose pool may hold the database.
            open_mcp_pool(&path).await
        };
        ferryx_hub::holder::set_standby(standby);
        let pool = match opened {
            Ok(pool) => pool,
            Err(error) => {
                eprintln!("ferryx mcp: {error}");
                return 1;
            }
        };
        let context = Arc::new(ferryx_hub::mcp::McpContext {
            control: bridge.clone(),
            launcher: bridge,
            pool,
            meta_session_id: config.meta_session_id.unwrap_or_else(|| "meta".into()),
            tracker_token: config.tracker_owner_token.unwrap_or_default(),
            owner_route: Some(Arc::new(DaemonOwnerRoute)),
            // This process runs no hub generation: its writes wake nothing here, and the
            // daemon's dispatcher and scheduler pick them up on their rescans.
            runtime: ferryx_hub::supervisor::SupervisorRuntime::new(),
        });
        let follower =
            follow_mcp_role(started_on_standby, lease_configured, ask_daemon_role, ferryx_hub::holder::set_standby);
        tokio::select! {
            served = ferryx_hub::mcp::serve(context) => match served {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("ferryx mcp: {error}");
                    1
                }
            },
            () = follower => 0,
        }
    })
}

/// The `ferryx-cli mcp` database open: a plain open that leaves a staged checkpoint import
/// (`hub.sqlite.incoming`) for the daemon's hub open to swap in.
async fn open_mcp_pool(path: &std::path::Path) -> Result<ferryx_hub::goals::SqlitePool, HubError> {
    ferryx_hub::storage::connect(path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bridge whose gateway is a test daemon's state, with machine services over a catalog
    /// in `root`.
    async fn machine_bridge() -> (tempfile::TempDir, DaemonBridge) {
        crate::ipc::run_blocking(|| {
            let root = tempfile::tempdir().expect("temporary daemon root");
            let server = crate::daemon::server::DaemonServer::new_with_paths(
                Some(root.path().join("config")),
                Some(root.path().join("auth")),
            );
            let gateway = Arc::clone(server.remote_state());
            assert!(gateway.machine_services.is_some(), "the daemon state carries machine services");
            Ok((root, DaemonBridge::new(DaemonClient::new(), Some(gateway))))
        })
        .await
        .expect("machine bridge")
    }

    fn machine_catalog(bridge: &DaemonBridge) -> crate::remote::workspace_catalog::Catalog {
        let gateway = bridge.gateway.as_ref().expect("gateway");
        gateway.machine_services.as_ref().expect("services").workspaces.catalog().expect("catalog")
    }

    /// A temp repo with one commit and a linked worktree `<repo>-lanes/lane` outside its root,
    /// the layout the hub's lanes use.
    fn repo_with_lane() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).expect("repo dir");
        let git = |args: &[&str]| {
            crate::worktree::git::run_git(&repo, args).expect("git command");
        };
        git(&["init"]);
        git(&["config", "user.name", "Ferryx Test"]);
        git(&["config", "user.email", "test@ferryx.dev"]);
        std::fs::write(repo.join("README.md"), "# Test\n").expect("write README");
        git(&["add", "README.md"]);
        git(&["commit", "-m", "Initial commit"]);
        let lane = dir.path().join("repo-lanes").join("lane");
        let lane_arg = lane.to_str().expect("utf-8 lane path").to_owned();
        git(&["worktree", "add", "-b", "lane", &lane_arg]);
        (dir, lane)
    }

    #[tokio::test]
    async fn a_configured_workspace_is_used_without_registering_one() {
        let (_root, bridge) = machine_bridge().await;
        let before = machine_catalog(&bridge);
        let workspace = bridge
            .lane_workspace_with(Some("ws-configured".into()), "/not/a/lane")
            .await
            .expect("override");
        assert_eq!(workspace, "ws-configured");
        let after = machine_catalog(&bridge);
        assert_eq!(after.revision.0, before.revision.0, "the override registers nothing");
        assert_eq!(after.workspaces.len(), before.workspaces.len());
    }

    #[tokio::test]
    async fn an_unset_workspace_registers_the_lane_worktree_as_its_own_machine_root() {
        let (_root, bridge) = machine_bridge().await;
        let (_repo, lane) = crate::ipc::run_blocking(|| Ok(repo_with_lane())).await.expect("repo");
        let canonical = std::fs::canonicalize(&lane).expect("canonical lane");
        let cwd = lane.to_str().expect("utf-8 lane path").to_owned();

        // A blank override counts as unset.
        let first = bridge.lane_workspace_with(Some("  ".into()), &cwd).await.expect("registered");
        let catalog = machine_catalog(&bridge);
        let row = catalog.workspaces.get(&first).expect("catalog row");
        assert_eq!(row.repo_root, canonical, "the lane worktree is the workspace root");
        assert!(catalog.ownership.get(&first).is_some_and(|owner| owner.machine));

        let second = bridge.lane_workspace_with(None, &cwd).await.expect("registered again");
        assert_eq!(second, first, "the same lane reuses its workspace");
        assert_eq!(machine_catalog(&bridge).workspaces.len(), catalog.workspaces.len());

        let jail = crate::worktree::WorktreeManager::try_new(lane.clone()).expect("manager");
        assert_eq!(jail.repo_root(), canonical, "a pane cwd of the lane passes the root jail");
    }

    /// A paired send re-reads its claim right before the wire send: a correction committed
    /// after the dispatcher confirmed the claim (here by another process, whose runtime revokes
    /// nothing in this generation) refuses the send before any byte, and revokes the request in
    /// this generation's fence so the dispatcher releases the claim.
    #[tokio::test]
    async fn a_paired_send_is_refused_when_the_goal_moved_after_its_claim() {
        use ferryx_hub::goals::contract::RequirementSpec;
        use ferryx_hub::goals::GoalMode;
        use ferryx_hub::supervisor::{self as sv, AdmitRequest, ChannelProvider, ExecutionKind, ExecutionTarget};
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let owner = "slack:T1:U-owner";
        let (identity, project, _) =
            sv::provision_owner(&pool, owner, "ferryx", "github.com/example/ferryx", "host-b", "/repo/.git")
                .await
                .unwrap();
        let request = AdmitRequest {
            supervisor_id: identity.supervisor_id,
            owner_principal: owner.into(),
            source_adapter: ChannelProvider::Desktop,
            source_message_id: "paired-1".into(),
            body: "Create result.txt containing READY.".into(),
            project_id: project.project_id,
            channel_binding_id: None,
            target: ExecutionTarget { kind: ExecutionKind::Pty, host_id: "host-b".into() },
            title: "Write result.txt".into(),
            cwd: "/repo".into(),
            instruction: "Create result.txt containing READY.".into(),
            requirements: vec![RequirementSpec {
                id: "r1".into(),
                text: "result.txt contains READY".into(),
                verifier: "test -f result.txt".into(),
            }],
            mode: GoalMode::Full,
            turn_limit: 5,
            operation_grant: sv::admission::OperationClass::BASELINE.to_vec(),
        };
        // This task holds the lease, whatever gate another test installed for the process.
        ferryx_hub::holder::scope(Arc::new(|| true), async move {
            let supervisor = ferryx_hub::supervisor::SupervisorRuntime::new();
            let receipt = sv::admit_request(&pool, &supervisor, &request).await.unwrap().receipt;
            let request_id = receipt.dispatch_request_id.clone();
            sv::claim_dispatch(&pool, &supervisor, &request_id, 1, 1).await.unwrap();
            sv::confirm_claim_before_transmit(&pool, &supervisor, &request_id).await.unwrap();
            let bridge = DaemonBridge::new(DaemonClient::new(), None).for_generation(&supervisor, pool.clone());
            assert!(bridge.paired_claim_moved(&request_id).await.is_none(), "an unchanged claim may be sent");

            let elsewhere = ferryx_hub::supervisor::SupervisorRuntime::new();
            sv::revise_goal(&pool, &elsewhere, &receipt.goal_id, 1).await.unwrap();
            assert!(
                supervisor.revocations().check_before_typing(&request_id).is_ok(),
                "the correction revoked nothing in this generation"
            );
            // Through the bridge's own deliver path to the paired host, so the test fails if
            // the re-check before the wire send is removed.
            let send = ferryx_hub::agent_control::WorkerSend {
                host_id: Some("host-b".into()),
                session_id: "pane-1".into(),
                text: "Create result.txt containing READY.".into(),
                request_id: request_id.clone(),
            };
            let refused = ferryx_hub::agent_control::AgentControl::deliver(&bridge, &send).await;
            assert!(
                matches!(&refused, ferryx_hub::agent_control::Delivery::Refused { code }
                    if code.message().is_some_and(|message| message.starts_with(ferryx_hub::supervisor::delivery::SEND_REVOKED))),
                "a pre-write refusal: {refused:?}"
            );
            assert!(
                supervisor.revocations().check_before_typing(&request_id).is_err(),
                "revoked in this generation's fence, so the dispatcher releases the claim"
            );
        })
        .await;
    }

    /// Once a generation's tasks ended, nothing it installed for the process is left: no
    /// paired-lane transport, no dispatcher fence gate, and its runtime is no longer the one
    /// requests write through.
    #[tokio::test]
    async fn an_ended_generation_leaves_no_paired_transport_fence_gate_or_runtime_behind() {
        let supervisor = ferryx_hub::supervisor::SupervisorRuntime::new();
        let bridge = Arc::new(DaemonBridge::new(DaemonClient::new(), None));
        ferryx_hub::paired_lane::install(Arc::new(paired_lane::PairedLanes(bridge)));
        slot_set(
            &FENCE_GATE,
            Some(crate::agent_control::fence::dispatcher_fence_gate(DaemonClient::new(), None)),
        );
        slot_set(&SUPERVISOR_RUNTIME, Some(Arc::clone(&supervisor)));
        assert_eq!(generation_runtime().id(), supervisor.id());

        let mine = Installed {
            paired: ferryx_hub::paired_lane::installed_host(),
            fence_gate: slot_get(&FENCE_GATE),
        };
        // A real task, aborted by end(): it still sees the transport installed when it stops.
        let (seen_tx, seen) = tokio::sync::oneshot::channel::<bool>();
        struct OnStop(Option<tokio::sync::oneshot::Sender<bool>>);
        impl Drop for OnStop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(ferryx_hub::paired_lane::is_installed());
                }
            }
        }
        // Built before the spawn, so a task aborted before its first poll still drops it and sends.
        let stop = OnStop(Some(seen_tx));
        let task = tokio::spawn(async move {
            let _stop = stop;
            std::future::pending::<()>().await;
        });
        Generation { tasks: vec![task], mhc_supervisor: None, supervisor: Arc::clone(&supervisor), installed: mine }
            .end()
            .await;
        assert!(seen.await.unwrap(), "the transport was cleared only after the tasks finished");

        assert!(!ferryx_hub::paired_lane::is_installed(), "the paired-lane transport is cleared");
        assert!(slot_get(&FENCE_GATE).is_none(), "the fence gate is cleared");
        assert!(slot_get(&SUPERVISOR_RUNTIME).is_none(), "the runtime slot is cleared");
        assert_ne!(
            generation_runtime().id(),
            supervisor.id(),
            "a request now writes through a runtime of no generation"
        );
    }

    /// A generation that ends while a newer one already installed its transport and fence
    /// gate (a lease promotion overlapping the stand-down) leaves the newer ones in place.
    #[tokio::test]
    async fn an_ending_generation_keeps_a_newer_generations_transport_and_fence_gate() {
        let old = ferryx_hub::supervisor::SupervisorRuntime::new();
        let old_host: Arc<dyn ferryx_hub::paired_lane::PairedLaneHost> =
            Arc::new(paired_lane::PairedLanes(Arc::new(DaemonBridge::new(DaemonClient::new(), None))));
        let old_gate = crate::agent_control::fence::dispatcher_fence_gate(DaemonClient::new(), None);
        let new_host: Arc<dyn ferryx_hub::paired_lane::PairedLaneHost> =
            Arc::new(paired_lane::PairedLanes(Arc::new(DaemonBridge::new(DaemonClient::new(), None))));
        let new_gate = crate::agent_control::fence::dispatcher_fence_gate(DaemonClient::new(), None);
        ferryx_hub::paired_lane::install(Arc::clone(&new_host));
        slot_set(&FENCE_GATE, Some(Arc::clone(&new_gate)));
        Generation {
            tasks: vec![tokio::spawn(std::future::pending::<()>())],
            mhc_supervisor: None,
            supervisor: old,
            installed: Installed { paired: Some(old_host), fence_gate: Some(old_gate) },
        }
        .end()
        .await;
        let kept = ferryx_hub::paired_lane::installed_host().expect("the newer transport is kept");
        assert!(std::ptr::addr_eq(Arc::as_ptr(&kept), Arc::as_ptr(&new_host)));
        assert!(slot_get(&FENCE_GATE).is_some_and(|gate| Arc::ptr_eq(&gate, &new_gate)));
        ferryx_hub::paired_lane::clear_if(&new_host);
    }

    /// A paired send that is no supervisor dispatch (a lane oversight reminder) is not
    /// re-checked against the dispatch table: it goes as before.
    #[tokio::test]
    async fn a_paired_send_that_is_no_dispatch_is_not_refused() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let supervisor = ferryx_hub::supervisor::SupervisorRuntime::new();
        let bridge = DaemonBridge::new(DaemonClient::new(), None).for_generation(&supervisor, pool);
        assert!(bridge.paired_claim_moved("lane-oversight-lane-a-1").await.is_none());
    }

    #[tokio::test]
    async fn an_unset_workspace_outside_the_daemon_is_a_config_error() {
        let bridge = DaemonBridge::new(DaemonClient::new(), None);
        let error = bridge.lane_workspace_with(None, "/tmp").await.expect_err("no gateway");
        assert!(matches!(error, HubError::Config(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_malformed_lane_cwd_is_refused_without_a_catalog_row() {
        let (root, bridge) = machine_bridge().await;
        let before = machine_catalog(&bridge).workspaces.len();
        let missing = root.path().join("missing-lane");
        for cwd in ["relative/lane", missing.to_str().expect("utf-8 path")] {
            let error = bridge.lane_workspace_with(None, cwd).await.expect_err(cwd);
            assert!(matches!(error, HubError::Message(_)), "{cwd}: {error:?}");
        }
        assert_eq!(machine_catalog(&bridge).workspaces.len(), before);
    }

    /// Which agents a fake host has installed.
    fn installed_on(host: &'static [&'static str]) -> impl Fn(&str) -> bool {
        move |command| host.contains(&command)
    }

    #[test]
    fn a_lane_agent_prefers_the_configured_one_when_it_is_installed() {
        let agent = lane_agent(Some("codex"), installed_on(&["claude", "codex"])).expect("codex");
        assert_eq!(agent.id, "codex");
        assert_eq!(agent.command_names[0], "codex", "the launched command is the agent's own");
    }

    #[test]
    fn a_lane_agent_falls_back_to_the_first_installed_candidate() {
        let agent = lane_agent(None, installed_on(&["mhc", "claude"])).expect("claude");
        assert_eq!(agent.id, "claude", "the preference order decides, not the install order");
    }

    #[test]
    fn the_preference_order_lists_claude_before_codex() {
        let claude = lane_agent(None, installed_on(&["codex", "claude"])).expect("claude");
        assert_eq!(claude.id, "claude");
        assert_eq!(claude.command_names, &["claude"]);
        let codex = lane_agent(None, installed_on(&["codex", "mhc"])).expect("codex");
        assert_eq!(codex.id, "codex");
    }

    /// The engine's agent CLI is `mhc`, but its registry id is `maho`: a lane must resolve the
    /// spec by id and launch `mhc`, or an engine-only host would look like it has no agent.
    #[test]
    fn an_engine_only_host_resolves_maho_for_its_mhc_command() {
        let agent = lane_agent(None, installed_on(&["mhc"])).expect("maho");
        assert_eq!(agent.id, "maho");
        assert_eq!(
            agent.command_names.first().copied(),
            Some("mhc"),
            "the launched command is mhc; the id only names the spec"
        );
    }

    #[test]
    fn a_configured_agent_that_is_not_installed_is_not_replaced_silently() {
        assert!(
            lane_agent(Some("codex"), installed_on(&["claude"])).is_none(),
            "a lane never runs under an agent the owner did not choose"
        );
        assert!(
            lane_agent(Some("not-an-agent"), installed_on(&["claude"])).is_none(),
            "an unknown id is a refusal, not a fallback"
        );
    }

    #[test]
    fn a_host_with_no_installed_agent_names_no_lane_agent() {
        assert!(
            lane_agent(None, installed_on(&[])).is_none(),
            "the caller holds the goal LAUNCH_FAILED instead of typing into a shell"
        );
    }

    /// Without this test an unchanged callback could flood the owner channel, or a changed PR
    /// with an unchanged lifecycle revision could be suppressed by comparing revisions only.
    #[tokio::test]
    async fn panel_lanes_suppresses_identical_content_but_publishes_pr_and_settle_changes() {
        use ferryx_hub::lanes::lifecycle::{self, LaneLifecycleModel, LifecycleOp};
        let pool = ferryx_hub::storage::memory().await.expect("database");
        let now = "2026-11-15T00:00:00Z";
        lifecycle::apply(&pool, "w:publication/ledger", "publication", "/code/ledger", &LifecycleOp::Activate, None, now)
            .await.expect("active row");
        let mut model: LaneLifecycleModel = lifecycle::model(&pool, now).await.expect("model");
        let mut events = subscribe_panel_events();
        let mut next_lanes = || {
            while let Ok(frame) = events.try_recv() {
                if frame["type"] == PANEL_LANES_EVENT { return Some(frame); }
            }
            None
        };
        publish_panel_lanes(&model);
        assert_eq!(next_lanes().expect("initial frame"), json!({ "type": PANEL_LANES_EVENT, "model": model }));
        publish_panel_lanes(&model.clone());
        assert!(next_lanes().is_none(), "same content is not republished");

        let row = &mut model.sections[0].rows[0];
        row.pull_request = Some(ferryx_hub::lanes::pull_request::LanePullRequest {
            lane_key: "ledger".into(), repo: "acme/ledger".into(), pr_number: 12, state: "merged".into(),
            url: "https://github.com/acme/ledger/pull/12".into(), title: "Ledger".into(),
            head_branch: "lane/ledger".into(), observed_at: now.into(),
        });
        publish_panel_lanes(&model);
        let merged = next_lanes().expect("PR change frame");
        assert_eq!(merged["model"]["sections"][0]["rows"][0]["pullRequest"]["state"], "merged");
        model.sections[0].rows[0].effective_state = "settled".into();
        model.sections[0].rows[0].state = "settled".into();
        publish_panel_lanes(&model);
        assert_eq!(next_lanes().expect("settle frame")["model"]["sections"][0]["rows"][0]["effectiveState"], "settled");
        publish_panel_lanes(&model);
        assert!(next_lanes().is_none(), "settled content is also deduplicated");
    }

    fn standby_under(holder: &str) -> crate::daemon::supervisor_lease_role::Role {
        crate::daemon::supervisor_lease_role::Role::Standby {
            holder_machine_id: Some(holder.to_owned()),
            holder_label: None,
            fence: Some(1),
        }
    }

    /// A holder move (B -> C) pairs this standby to the new holder at once, not on the next
    /// 300 s pull; a role naming the same holder again does not pair again.
    #[tokio::test(start_paused = true)]
    async fn a_newly_named_holder_is_paired_at_once_and_an_unchanged_one_is_not_repaired() {
        use holder_link::tests::{FakeAccount, FakeHosts};
        let limit = std::time::Duration::from_secs(1);
        let link = Arc::new(holder_link::HolderLink::new());
        let hosts = Arc::new(FakeHosts::default());
        let account = Arc::new(FakeAccount { session: true, grants: parking_lot::Mutex::new(Vec::new()) });
        let (paired_tx, mut paired) = tokio::sync::mpsc::unbounded_channel();
        let (roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
        let follower = {
            let (link, hosts, account) = (Arc::clone(&link), Arc::clone(&hosts), Arc::clone(&account));
            tokio::spawn(async move {
                let pairing_link = Arc::clone(&link);
                follow_holder_pairing_with(roles, "mach-a".into(), &link, move |holder| {
                    let (link, hosts, account) = (Arc::clone(&pairing_link), Arc::clone(&hosts), Arc::clone(&account));
                    let paired_tx = paired_tx.clone();
                    async move {
                        let host = link.holder_host(&holder, hosts.as_ref(), account.as_ref()).await;
                        let _ = paired_tx.send((holder.machine_id, host.is_some()));
                    }
                })
                .await;
            })
        };

        let first = tokio::time::timeout(limit, paired.recv()).await.expect("paired at once").unwrap();
        assert_eq!(first, (Some("mach-b".to_owned()), true));

        // The same holder under a renewed fence: no second pairing, even well past the backoff.
        roles_tx.send_replace(crate::daemon::supervisor_lease_role::Role::Standby {
            holder_machine_id: Some("mach-b".into()),
            holder_label: None,
            fence: Some(2),
        });
        tokio::time::sleep(holder_link::PAIRING_RETRY * 2).await;
        assert!(paired.try_recv().is_err(), "an unchanged holder was paired again");

        let moved = tokio::time::Instant::now();
        roles_tx.send_replace(standby_under("mach-c"));
        let second = tokio::time::timeout(limit, paired.recv()).await.expect("paired without the 300 s pull").unwrap();
        assert_eq!(second, (Some("mach-c".to_owned()), true));
        assert!(moved.elapsed() < limit);
        assert_eq!(*account.grants.lock(), vec!["mach-b".to_owned(), "mach-c".to_owned()]);
        assert_eq!(link.pairing_state(), "paired");

        drop(roles_tx);
        tokio::time::timeout(limit, follower).await.expect("ends with the role stream").unwrap();
    }

    /// Pull outcomes a test scripts: the instant of every pull, answered from `stored`.
    fn scripted_pulls(
        stored: impl Fn(usize) -> bool + Send + 'static,
    ) -> (impl FnMut() -> std::future::Ready<bool>, tokio::sync::mpsc::UnboundedReceiver<tokio::time::Instant>) {
        let (pulled_tx, pulled) = tokio::sync::mpsc::unbounded_channel();
        let mut count = 0;
        let pull = move || {
            let _ = pulled_tx.send(tokio::time::Instant::now());
            count += 1;
            std::future::ready(stored(count))
        };
        (pull, pulled)
    }

    fn drained(pulled: &mut tokio::sync::mpsc::UnboundedReceiver<tokio::time::Instant>) -> Vec<tokio::time::Instant> {
        std::iter::from_fn(|| pulled.try_recv().ok()).collect()
    }

    /// Q6: a standby whose holder has no checkpoint yet pulls again soon (the old code pulled
    /// once) and stops as soon as the holder's supervisor identity is known.
    #[tokio::test(start_paused = true)]
    async fn the_first_standby_pull_retries_until_the_holder_identity_is_known() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
        let pulls = Arc::new(AtomicUsize::new(0));
        let (pulled, known_after) = (Arc::clone(&pulls), Arc::clone(&pulls));
        let started = tokio::time::Instant::now();

        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            pull_until_holder_checkpoint(
                roles,
                "mach-a".into(),
                FIRST_PUBLISH_RETRY,
                crate::supervisor_checkpoint::PUBLISH_EVERY,
                move || {
                    pulled.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(false)
                },
                move || {
                    let known = (known_after.load(Ordering::SeqCst) >= 3).then(|| "sv-holder".to_owned());
                    async move { known }
                },
            ),
        )
        .await
        .expect("the loop returns once the identity is known");

        assert_eq!(pulls.load(Ordering::SeqCst), 3, "pulled until the identity was known, then stopped");
        assert_eq!(started.elapsed(), FIRST_PUBLISH_RETRY * 3, "after 5 s, then 10 s");
    }

    /// Run m: a stored holder checkpoint that names no identity (a young holder's first one,
    /// published before its supervisor was set up) does not end the retry; it ends once the
    /// holder's identity is known.
    #[tokio::test(start_paused = true)]
    async fn the_first_standby_pull_keeps_pulling_past_a_checkpoint_without_identity() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
        let pulls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&pulls);
        let (pull, mut pulled) = scripted_pulls(move |count| {
            counted.store(count, Ordering::SeqCst);
            true
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(120),
            pull_until_holder_checkpoint(
                roles,
                "mach-a".into(),
                FIRST_PUBLISH_RETRY,
                crate::supervisor_checkpoint::PUBLISH_EVERY,
                pull,
                move || {
                    let known = (pulls.load(Ordering::SeqCst) >= 4).then(|| "sv-holder".to_owned());
                    async move { known }
                },
            ),
        )
        .await
        .expect("the loop returns once the identity is known");
        assert_eq!(drained(&mut pulled).len(), 4, "stored checkpoints without identity kept it pulling");
    }

    /// Run m: a hold whose checkpoints name no supervisor identity yet publishes again after
    /// 5 s, then backs off to the publish interval instead of exporting every 5 s forever.
    #[test]
    fn the_first_publish_retry_backs_off_to_the_publish_interval() {
        let every = crate::supervisor_checkpoint::PUBLISH_EVERY;
        let retries: Vec<_> = (0..8).map(|failed| first_publish_retry(failed, every)).collect();
        let secs: Vec<u64> = retries.iter().map(std::time::Duration::as_secs).collect();
        assert_eq!(secs[..6], [5, 5, 10, 20, 40, 80]);
        assert!(retries.iter().all(|retry| *retry <= every), "{retries:?}");
        assert_eq!(first_publish_retry(40, every), every);
        assert_eq!(first_publish_retry(u32::MAX, every), every);
    }

    /// F2: a holder that never publishes (or whose pulls keep failing) is pulled with a backoff
    /// capped at the publish interval, not every 5 s: 17 pulls in an hour instead of 720.
    #[tokio::test(start_paused = true)]
    async fn the_first_standby_pull_backs_off_to_the_publish_interval() {
        let every = crate::supervisor_checkpoint::PUBLISH_EVERY;
        let (_roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
        let (pull, mut pulled) = scripted_pulls(|_| false);
        let retry = tokio::spawn(pull_until_holder_checkpoint(
            roles,
            "mach-a".into(),
            FIRST_PUBLISH_RETRY,
            every,
            pull,
            || async { None::<String> },
        ));
        // Paused clock: the runtime jumps straight through the loop's timers.
        tokio::time::sleep(std::time::Duration::from_secs(60 * 60)).await;
        retry.abort();

        let pulls = drained(&mut pulled);
        assert!(pulls.len() <= 17, "{} pulls in an hour", pulls.len());
        let gaps: Vec<_> = pulls.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(gaps.first(), Some(&FIRST_PUBLISH_RETRY));
        assert!(gaps.iter().all(|gap| *gap <= every), "{gaps:?}");
        assert_eq!(gaps.last(), Some(&every), "capped at the publish interval: {gaps:?}");
    }

    /// Q6: the retry pauses while this machine is not standby under another holder and pulls
    /// again when it is (the old code pulled once and returned for good).
    #[tokio::test(start_paused = true)]
    async fn the_first_standby_pull_pauses_off_standby_and_resumes_under_a_new_holder() {
        let limit = std::time::Duration::from_secs(60);
        let (roles_tx, roles) = tokio::sync::watch::channel(standby_under("mach-b"));
        let (pull, mut pulled) = scripted_pulls(|_| false);
        let retry = tokio::spawn(pull_until_holder_checkpoint(
            roles,
            "mach-a".into(),
            FIRST_PUBLISH_RETRY,
            crate::supervisor_checkpoint::PUBLISH_EVERY,
            pull,
            || async { None::<String> },
        ));
        for _ in 0..2 {
            tokio::time::timeout(limit, pulled.recv()).await.expect("pulled again soon").unwrap();
        }

        roles_tx.send_replace(crate::daemon::supervisor_lease_role::Role::Holder { fence: 2 });
        tokio::time::sleep(crate::supervisor_checkpoint::PUBLISH_EVERY * 2).await;
        assert!(pulled.try_recv().is_err(), "no pull while this machine holds the lease");

        roles_tx.send_replace(standby_under("mach-c"));
        tokio::time::timeout(limit, pulled.recv()).await.expect("pulled under the new holder").unwrap();
        tokio::time::timeout(limit, pulled.recv()).await.expect("on the short retry again").unwrap();

        drop(roles_tx);
        tokio::time::timeout(crate::supervisor_checkpoint::PUBLISH_EVERY, retry)
            .await
            .expect("the loop ends with the role stream")
            .unwrap();
    }

    /// Plan todo 9 wiring: the lease a committed predecessor recorded reaches the successor's
    /// lease client config exactly once; a later client (a hub restart) acquires normally.
    #[test]
    fn the_lease_client_config_carries_the_lease_handed_over_at_commit() {
        use crate::daemon::handover::HandoverManager;
        use crate::daemon::handover_transaction::{HandoverState, HandoverTransaction, SupervisorLeaseTransfer};
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("legacy.sock");
        let identity = legacy.to_string_lossy().into_owned();
        let lease = SupervisorLeaseTransfer { machine_id: "rec-a".into(), fence: 7, deadline_unix_ms: 1_800_000_105_000 };
        let mut record = HandoverTransaction::new_simple(&identity, &identity, 1, 0, 0, 0, &identity);
        record.state = HandoverState::Retired;
        record.supervisor_lease = Some(lease.clone());
        std::fs::write(legacy.with_extension("transaction"), serde_json::to_vec(&record).unwrap()).unwrap();

        let successor = HandoverManager::new(root.path().join("successor.sock"));
        successor.adopt_recorded_supervisor_lease(&legacy);
        let config = lease_client_config("rec-a".to_owned(), Some("acct".to_owned()), &successor);
        assert_eq!(config.handed_over, Some(lease));
        assert_eq!((config.machine_id.as_str(), config.account.as_deref()), ("rec-a", Some("acct")));
        let again = lease_client_config("rec-a".to_owned(), Some("acct".to_owned()), &successor);
        assert_eq!(again.handed_over, None, "handed over once");
    }

    /// `ferryx-cli mcp` runs beside the daemon, whose pool may hold the database: its open
    /// never swaps a staged import in.
    #[tokio::test]
    async fn the_mcp_open_leaves_a_staged_import_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("hub.sqlite");
        ferryx_hub::storage::connect(&live).await.unwrap().close().await;
        let incoming = dir.path().join(ferryx_hub::checkpoint_import::INCOMING_DB);
        std::fs::write(&incoming, b"staged import").unwrap();
        let pool = open_mcp_pool(&live).await.unwrap();
        pool.close().await;
        assert_eq!(std::fs::read(&incoming).unwrap(), b"staged import", "still staged");
        let swapped = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| entry.file_name().to_string_lossy().contains(".pre-move-"));
        assert!(!swapped, "the live database was not moved aside");
    }

    #[test]
    fn only_an_accepted_worker_report_tells_the_views_to_read_again() {
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(None, None);
        let state = daemon.remote_state();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
        let sink = Arc::clone(&seen);
        state.set_desktop_event_sink(Arc::new(move |event, payload| {
            sink.lock().unwrap().push((event.to_owned(), payload));
        }));

        let refused = json!({"ok": false, "code": "NOT_FOUND", "message": "not bound"});
        assert!(!announce_worker_report(state, &refused));
        assert!(!announce_worker_report(state, &json!({"laneKey": "x"})));
        assert!(seen.lock().unwrap().is_empty(), "a refused report announces nothing");

        let accepted = json!({"ok": true, "wakeEventId": "lane_event:3", "duplicate": false});
        assert!(announce_worker_report(state, &accepted));
        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, crate::remote::server::agent_control_service::SUPERVISOR_CHANGED_EVENT);
        assert_eq!(events[0].1["supervisorReport"], true);
    }

    #[test]
    fn each_hub_pane_launch_gets_its_own_spawn_request_id() {
        let first = hub_spawn_request_id();
        let second = hub_spawn_request_id();
        assert_ne!(
            first, second,
            "a reused id replays the earlier spawn's pane"
        );
        let prefix = format!("hub-{}-", std::process::id());
        assert!(
            first.starts_with(&prefix) && second.starts_with(&prefix),
            "{first} {second}"
        );
    }

    #[test]
    fn a_persons_relayed_words_are_not_supervisor_input() {
        assert!(relayed_from_a_person(Some(
            "slack-approval:local:pane-1:rev-42:prompt-9"
        )));
        assert!(relayed_from_a_person(Some("chat-lane:ledger-1700")));
        assert!(relayed_from_a_person(Some("lane-ledger-owner-msg7")));
        assert!(!relayed_from_a_person(Some("hub-auto-prompt-3")));
        assert!(!relayed_from_a_person(Some("lane-ledger-drive-2")));
        assert!(!relayed_from_a_person(None));
    }

    #[test]
    fn run_now_parses_its_flags() {
        let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            RunNow::parse(&args(&["nightly", "--json", "--started-by", "verifier:g1"])),
            Some(RunNow { job: "nightly".into(), json: true, started_by: "verifier:g1".into() })
        );
        let plain = RunNow::parse(&args(&["nightly"])).unwrap();
        assert_eq!(plain.started_by, "run-now");
        assert!(!plain.json);
        let line: Value = serde_json::from_str(plain.line().trim()).unwrap();
        assert_eq!(line, json!({"id": "nightly", "startedBy": "run-now"}));
        for bad in [&[][..], &["--json"][..], &["a", "b"][..], &["a", "--started-by"][..], &["a", "--force"][..]] {
            assert_eq!(RunNow::parse(&args(bad)), None, "{bad:?}");
        }
        assert_eq!(hub_cron_cli(&args(&["run-now"])), 2);
    }

    #[test]
    fn run_now_exits_zero_only_for_a_successful_receipt() {
        let request = RunNow { job: "nightly".into(), json: true, started_by: "run-now".into() };
        let receipt = |status: &str, error: Option<&str>, delivery: Option<&str>| {
            json!({"job_id": "nightly", "run_id": "r1", "status": status, "output": "ok",
                   "last_delivery_error": delivery, "error": error})
            .to_string()
        };
        assert_eq!(report_run_now(&request, &receipt("succeeded", None, None)), 0);
        assert_eq!(report_run_now(&request, &receipt("failed", Some("boom"), None)), 1);
        assert_eq!(report_run_now(&request, &receipt("succeeded", None, Some("slack down"))), 1);
        assert_eq!(report_run_now(&request, "not json"), 1);
    }

    /// A stub hub on a real run-now socket: it records the request line and answers `receipt`.
    #[cfg(unix)]
    fn stub_run_now_socket(receipt: &'static str) -> (tempfile::TempDir, std::path::PathBuf, std::thread::JoinHandle<String>) {
        use std::io::{BufRead, Write};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("cron-run-now.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let served = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            reader.get_mut().write_all(format!("{receipt}\n").as_bytes()).unwrap();
            line
        });
        (dir, socket, served)
    }

    #[cfg(unix)]
    #[test]
    fn run_now_over_the_socket_exits_by_the_receipt() {
        let request = RunNow { job: "nightly".into(), json: true, started_by: "verifier:g1".into() };
        let (_dir, socket, served) = stub_run_now_socket(
            r#"{"job_id":"nightly","run_id":"r1","status":"succeeded","output":"ok","last_delivery_error":null,"error":null}"#,
        );
        let receipt = run_now_over_socket(&socket, &request).unwrap();
        assert_eq!(report_run_now(&request, &receipt), 0);
        let sent: Value = serde_json::from_str(served.join().unwrap().trim()).unwrap();
        assert_eq!(sent, json!({"id": "nightly", "startedBy": "verifier:g1"}));
        let (_dir, socket, served) = stub_run_now_socket(
            r#"{"job_id":"nightly","run_id":"r2","status":"failed","output":null,"last_delivery_error":null,"error":"exit 3"}"#,
        );
        let receipt = run_now_over_socket(&socket, &request).unwrap();
        assert_eq!(report_run_now(&request, &receipt), 1);
        served.join().unwrap();
    }

    /// Without the unix socket the CLI runs the job in-process (its recorded caller is tested
    /// in `ferryx_hub::schedule`); a missing database is a failure, never a silent success.
    #[cfg(not(unix))]
    #[test]
    fn run_now_without_a_socket_needs_the_hub_database() {
        let dir = tempfile::tempdir().unwrap();
        let request = RunNow { job: "nightly".into(), json: true, started_by: "verifier:g1".into() };
        assert!(run_now_in_process(&dir.path().join("missing.sqlite"), &request).is_err());
    }

    #[test]
    fn approve_rerun_needs_a_numeric_problem_id() {
        assert_eq!(hub_cron_cli(&["approve-rerun".into(), "abc".into()]), 2);
        assert_eq!(hub_cron_cli(&["approve-rerun".into()]), 2);
    }

    #[test]
    fn goal_refusals_map_to_the_cli_exit_codes() {
        use crate::agent_control::{exit_code_for, EXIT_INVALID, EXIT_NOT_FOUND, EXIT_REFUSED};
        use ferryx_hub::goals::GoalError;
        let conflict = SupervisorGoalError::from(GoalError::TurnInFlight("ledger".into()));
        assert_eq!(conflict.code(), "REQUEST_CONFLICT");
        assert_eq!(exit_code_for(conflict.code()), EXIT_REFUSED);
        let missing = SupervisorGoalError::from(GoalError::NoContract("ledger".into()));
        assert_eq!(exit_code_for(missing.code()), EXIT_NOT_FOUND);
        let invalid = SupervisorGoalError::from(GoalError::EmptyContract);
        assert_eq!(exit_code_for(invalid.code()), EXIT_INVALID);
        let decided = revision_refusal(GoalError::InvalidContract("revision 3 is already accepted".into()));
        assert_eq!(decided.code(), "REQUEST_CONFLICT");
        assert_eq!(SupervisorGoalError::Unavailable.code(), "SUPERVISOR_UNAVAILABLE");
    }

    /// The desktop goal actions reach the SUPERVISOR_OWNED fence: on a supervisor goal's lane a
    /// change is refused before anything is written, and show still answers.
    #[tokio::test]
    async fn a_desktop_goal_action_on_a_supervisor_lane_is_refused() {
        use crate::daemon::protocol::SupervisorGoalAction as Action;
        use ferryx_hub::goals::contract::{contract_of, RequirementSpec};
        use ferryx_hub::goals::GoalMode;
        use ferryx_hub::supervisor::{self as sv, AdmitRequest, ChannelProvider, ExecutionKind, ExecutionTarget};
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let owner = "slack:T1:U-owner";
        let (identity, project, _) =
            sv::provision_owner(&pool, owner, "ferryx", "github.com/example/ferryx", "host-a", "/repo/.git")
                .await
                .unwrap();
        let request = AdmitRequest {
            supervisor_id: identity.supervisor_id,
            owner_principal: owner.into(),
            source_adapter: ChannelProvider::Desktop,
            source_message_id: "d-1".into(),
            body: "Create result.txt containing READY.".into(),
            project_id: project.project_id,
            channel_binding_id: None,
            target: ExecutionTarget { kind: ExecutionKind::Pty, host_id: "host-a".into() },
            title: "Write result.txt".into(),
            cwd: "/repo".into(),
            instruction: "Create result.txt containing READY.".into(),
            requirements: vec![RequirementSpec {
                id: "r1".into(),
                text: "result.txt contains READY".into(),
                verifier: "test -f result.txt".into(),
            }],
            mode: GoalMode::Full,
            turn_limit: 5,
            operation_grant: sv::admission::OperationClass::BASELINE.to_vec(),
        };
        let lane = sv::admit_request(&pool, &ferryx_hub::supervisor::SupervisorRuntime::new(), &request).await.unwrap().receipt.lane_key;

        let refused = apply_goal_action(&pool, Action::Mode { lane_key: lane.clone(), mode: GoalMode::Off })
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, SupervisorGoalError::Conflict(message) if message.starts_with("SUPERVISOR_OWNED")),
            "{refused}"
        );
        assert_eq!(contract_of(&pool, &lane).await.unwrap().unwrap().mode, GoalMode::Full);
        let (shown, _) = apply_goal_action(&pool, Action::Show { lane_key: lane.clone() })
            .await
            .unwrap();
        assert_eq!(shown, lane);
        // A revision reaches the fence through its lane: proposed with the owner's words (the
        // lane title), it is neither accepted nor rejected through the legacy path.
        use ferryx_hub::goals::revision::{self, RevisionChange};
        let proposed = revision::propose(
            &pool,
            &lane,
            &RevisionChange::Waive { req_id: "r1".into() },
            "Write result.txt",
        )
        .await
        .unwrap();
        let base = contract_of(&pool, &lane).await.unwrap().unwrap().revision;
        for action in [
            Action::AcceptRevision { id: proposed.id },
            Action::RejectRevision { id: proposed.id },
        ] {
            let refused = apply_goal_action(&pool, action)
                .await
                .unwrap_err();
            assert!(
                matches!(&refused, SupervisorGoalError::Conflict(message) if message.starts_with("SUPERVISOR_OWNED")),
                "{refused}"
            );
        }
        assert_eq!(revision::list_pending(&pool, &lane).await.unwrap().len(), 1);
        assert_eq!(
            contract_of(&pool, &lane).await.unwrap().unwrap().revision,
            base
        );
    }

    /// Approving a legacy proposal is a typed historical refusal: the lane is not the
    /// supervisor's, so it passes the fence, and nothing is sent or changed.
    #[tokio::test]
    async fn approving_a_legacy_proposal_is_refused_as_history() {
        use crate::daemon::protocol::SupervisorGoalAction as Action;
        use ferryx_hub::goals::contract::{contract_of, set_contract, RequirementSpec};
        use ferryx_hub::goals::GoalMode;
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::lanes::state::insert_lane(&pool, "ledger", "Ledger", "lead", "/repo", "file marker")
            .await
            .unwrap();
        let requirement = RequirementSpec {
            id: "r1".into(),
            text: "reconcile runs".into(),
            verifier: "cargo test reconcile".into(),
        };
        set_contract(&pool, "ledger", &[requirement], GoalMode::Supervised, 5).await.unwrap();
        let before = contract_of(&pool, "ledger").await.unwrap().unwrap();
        let refused = apply_goal_action(&pool, Action::Approve { lane_key: "ledger".into() })
            .await
            .unwrap_err();
        assert!(matches!(&refused, SupervisorGoalError::LegacyLaneHistorical(_)), "{refused}");
        assert_eq!(refused.code(), ferryx_hub::lanes::runner::LEGACY_LANE_HISTORICAL);
        assert_eq!(contract_of(&pool, "ledger").await.unwrap().unwrap(), before);
    }

    /// `supervisor submit` binds the chosen pane at admission and `dispatch status` reads it
    /// back with its dispatch; a second goal on the same pane is refused SESSION_ALREADY_BOUND,
    /// and reading the status writes nothing.
    #[tokio::test]
    async fn dispatch_submit_binds_the_pane_and_status_reads_without_writing() {
        use crate::daemon::protocol::SupervisorDispatchAction as Action;
        use ferryx_hub::supervisor as sv;
        let pool = ferryx_hub::storage::memory().await.unwrap();
        sv::provision_owner(&pool, "qa-owner", "qa", "qa:qa", "paired-1", "/work/qa/.git").await.unwrap();
        let work: sv::admission::SubmitWork = serde_json::from_value(json!({
            "title": "Write result.txt",
            "instruction": "Create result.txt containing READY.",
            "requirements": [{"id": "r1", "text": "result.txt contains READY", "verifier": "test -f result.txt"}],
            "operations": ["edit"],
        }))
        .unwrap();
        let submit = |message_id: &str| Action::Submit {
            message_id: message_id.into(),
            body: "Create result.txt containing READY.".into(),
            host_id: Some("paired-1".into()),
            session_id: Some("pane-1".into()),
            work: Box::new(work.clone()),
        };
        let admitted = apply_dispatch_action(&pool, submit("m-1")).await.unwrap();
        assert_eq!(admitted["outcome"], "admitted", "{admitted}");
        let goal_id = admitted["receipt"]["goal_id"].as_str().unwrap().to_owned();
        let refused = apply_dispatch_action(&pool, submit("m-2")).await.unwrap_err();
        assert_eq!(refused.code(), sv::SESSION_ALREADY_BOUND, "{refused}");

        // Every row the status reads, in full (revision and timestamps included).
        let fingerprint = || async {
            (
                sv::goal_of(&pool, &goal_id).await.unwrap(),
                sv::execution_binding_of(&pool, &goal_id).await.unwrap(),
                sv::dispatches_of(&pool, &goal_id).await.unwrap(),
            )
        };
        let before = fingerprint().await;
        let status = apply_dispatch_action(&pool, Action::Status { goal_id: goal_id.clone() }).await.unwrap();
        assert_eq!(fingerprint().await, before, "a status read writes nothing");
        assert_eq!(status["goal"]["runState"], "ready", "{status}");
        assert_eq!(status["goal"]["revision"], 1);
        assert_eq!(status["binding"]["hostId"], "paired-1");
        assert_eq!(status["binding"]["providerSessionId"], "pane-1");
        let dispatches = status["dispatches"].as_array().unwrap();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0]["requestId"], admitted["receipt"]["dispatch_request_id"]);
        assert_eq!(dispatches[0]["state"], "ready");
        assert!(dispatches[0]["acceptedAt"].is_null() && dispatches[0]["uncertainCode"].is_null());

        let missing = apply_dispatch_action(&pool, Action::Status { goal_id: "00000000-0000-4000-8000-000000000000".into() })
            .await
            .unwrap_err();
        assert_eq!(missing.code(), "NOT_FOUND");
    }

    #[test]
    fn a_failed_control_reply_exits_nonzero() {
        assert_eq!(control_exit_code("{\"status\":\"ok\",\"op\":\"start\"}\n", false), 0);
        assert_eq!(
            control_exit_code("{\"status\":\"failed\",\"error\":\"hub start was not persisted\"}\n", false),
            1
        );
        assert_eq!(control_exit_code("{\"status\":\"ok\",\"healthy\":false}", false), 0);
        assert_eq!(control_exit_code("{\"status\":\"ok\",\"healthy\":false}", true), 1);
        assert_eq!(control_exit_code("{\"status\":\"ok\",\"healthy\":true}", true), 0);
    }

    async fn lane_pool() -> ferryx_hub::goals::SqlitePool {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::lanes::state::insert_lane(&pool, "ledger", "Ledger", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        ferryx_hub::lanes::state::set_pane(&pool, "ledger", "pane-1").await.unwrap();
        pool
    }

    async fn turn_rows(pool: &ferryx_hub::goals::SqlitePool) -> Vec<(String, Option<String>)> {
        ferryx_hub::goals::turns::turns_of(pool, "ledger")
            .await
            .unwrap()
            .into_iter()
            .map(|turn| (turn.origin.as_str().to_owned(), turn.text_excerpt))
            .collect()
    }

    #[tokio::test]
    async fn five_keystroke_notes_in_one_window_record_one_turn_without_text() {
        let pool = lane_pool().await;
        let bursts = KeystrokeBursts::default();
        let start = 1_000_000;
        let mut recorded = 0;
        for offset in 0..5 {
            if record_human_keystrokes(&pool, &bursts, "pane-1", start + offset * 100).await.unwrap() {
                recorded += 1;
            }
        }
        assert_eq!(recorded, 1);
        assert_eq!(turn_rows(&pool).await, vec![("human_correction".to_owned(), None)]);
        let window = crate::agent_control::policy::HUMAN_TYPING_WINDOW_MS;
        assert!(record_human_keystrokes(&pool, &bursts, "pane-1", start + window).await.unwrap());
        assert_eq!(turn_rows(&pool).await.len(), 2);
    }

    #[tokio::test]
    async fn keystrokes_in_a_pane_without_a_lane_record_nothing() {
        let pool = lane_pool().await;
        let bursts = KeystrokeBursts::default();
        assert!(!record_human_keystrokes(&pool, &bursts, "pane-9", 1_000).await.unwrap());
        assert!(turn_rows(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_relayed_send_records_a_human_correction_with_a_short_excerpt() {
        let pool = lane_pool().await;
        let op = AgentControlOp::Send {
            session_id: "pane-1".into(),
            text: format!("please also fix the docs {}", "and more ".repeat(80)),
            request_id: Some("lane-ledger-owner-msg7".into()),
        };
        assert!(record_control_turn(&pool, &op).await.unwrap());
        let rows = turn_rows(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "human_correction");
        let excerpt = rows[0].1.clone().unwrap();
        assert!(excerpt.starts_with("please also fix the docs"));
        assert!(excerpt.chars().count() <= 240);
    }

    /// The holder applies a standby's forwarded keystroke note to its own hub DB, attributed to
    /// the sender machine; an unknown kind writes nothing.
    #[tokio::test]
    async fn a_forwarded_keystroke_note_lands_in_the_holders_hub_db_with_the_sender_host() {
        let pool = lane_pool().await;
        ferryx_hub::lanes::state::set_host(&pool, "ledger", "mach-a").await.unwrap();
        let applied = apply_observation_to(
            &pool,
            "mach-a",
            json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 9_000_000_u64}),
        )
        .await
        .unwrap();
        assert_eq!(applied, json!({"ok": true, "recorded": true, "hostId": "mach-a"}));
        assert_eq!(turn_rows(&pool).await, vec![("human_correction".to_owned(), None)]);
        let refused = apply_observation_to(&pool, "mach-a", json!({"kind": "other"})).await.unwrap_err();
        assert_eq!(refused.code, "INVALID_REQUEST");
        assert_eq!(turn_rows(&pool).await.len(), 1);
    }

    fn paired_host(machine_id: &str) -> crate::paired_host::inventory::HostView {
        use crate::paired_host::inventory::{host_key, AuthStatus, GrantScope};
        crate::paired_host::inventory::HostView {
            host_id: host_key("https://relay.test", machine_id).unwrap(),
            relay_origin: "https://relay.test".into(),
            machine_id: machine_id.into(),
            display_label: "Laptop A".into(),
            grant_scope: GrantScope::Machine,
            generation: crate::scoped_contracts::Epoch(1),
            auth_status: AuthStatus::Paired,
            online: true,
            ssh_host_id: None,
            device_id: None,
            unavailable_reason: None,
            published_origins: Vec::new(),
        }
    }

    /// Paired machine hosts the relay did not list are named by label, and a shortfall the
    /// paired hosts cannot name is counted; an older relay (no list) names nobody.
    #[test]
    fn machines_without_lease_names_paired_hosts_the_relay_did_not_list() {
        use crate::daemon::supervisor_lease_client::LeasePeers;
        let mut desk = paired_host("mach-c");
        desk.display_label = "Desk".into();
        let hosts = [paired_host("mach-a"), desk.clone()];
        let peers = |capable: &[&str], count| LeasePeers {
            capable: capable.iter().map(|id| (*id).to_owned()).collect(),
            account_machine_count: Some(count),
        };

        assert!(machines_without_lease(None, &hosts).is_empty(), "an older relay names nobody");
        assert!(machines_without_lease(Some(&peers(&["me", "mach-a", "mach-c"], 3)), &hosts).is_empty());
        assert_eq!(machines_without_lease(Some(&peers(&["me", "mach-a"], 3)), &hosts), ["Desk"]);
        assert_eq!(
            machines_without_lease(Some(&peers(&["me"], 4)), &hosts),
            ["Laptop A", "Desk", "1 unpaired machine"]
        );
        assert_eq!(machines_without_lease(Some(&peers(&["me"], 3)), &[]), ["2 unpaired machines"]);

        let mut offline_desk = paired_host("mach-off");
        offline_desk.display_label = "Offline Desk".into();
        offline_desk.online = false;
        assert!(
            !machines_without_lease(Some(&peers(&["me", "mach-a", "mach-c"], 4)), &[paired_host("mach-a"), desk, offline_desk])
                .contains(&"Offline Desk".to_owned()),
            "offline paired hosts are not running a competing supervisor"
        );
    }

    /// A forwarding standby is the holder's paired host `<origin>/host/<machine>`, the key the
    /// holder bound its panes under, never its bare machine id; an unpaired machine maps to none.
    #[test]
    fn a_forwarding_standby_maps_to_the_holders_paired_host_key() {
        let hosts = [paired_host("mach-a"), paired_host("mach-c")];
        assert_eq!(observer_host(&hosts, "mach-a").as_deref(), Some("https://relay.test/host/mach-a"));
        assert_eq!(observer_host(&hosts, "mach-z"), None);
    }

    /// The observe entry point the HTTP route calls attributes an observation to the calling
    /// device's machine, mapped to the paired host key this holder bound its panes under: never
    /// the holder's own (`local`) lane with the same pane id, never the bare machine id. A
    /// device naming no machine, or a machine this holder has not paired, writes nothing.
    #[tokio::test]
    async fn an_observation_is_attributed_to_the_calling_devices_paired_host() {
        set_lease_gate(None);
        let pool = lane_pool().await;
        let hosts = [paired_host("mach-a"), paired_host("mach-c")];
        let host_a = observer_host(&hosts, "mach-a").unwrap();
        ferryx_hub::lanes::state::insert_lane(&pool, "remote-ledger", "Remote", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        ferryx_hub::lanes::state::set_pane(&pool, "remote-ledger", "pane-1").await.unwrap();
        ferryx_hub::lanes::state::set_host(&pool, "remote-ledger", &host_a).await.unwrap();
        let effects = CountingEffects::new();
        let (launch, _) = test_launch(pool.clone(), HubConfig::default(), &effects);
        publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));
        let op = AgentControlOp::Send {
            session_id: "pane-1".into(),
            text: "please also fix the docs".into(),
            request_id: Some("lane-ledger-owner-msg9".into()),
        };
        let observation = json!({"kind": "agentControlInput", "op": op});
        let remote_rows = || {
            let pool = pool.clone();
            async move { ferryx_hub::goals::turns::turns_of(&pool, "remote-ledger").await.unwrap().len() }
        };

        let applied = apply_observation(Some("mach-a"), &hosts, observation.clone()).await.unwrap();
        assert_eq!(applied["hostId"], host_a.as_str(), "attributed to the caller's paired host");
        assert_eq!(applied["recorded"], true);
        assert_eq!(remote_rows().await, 1, "the caller's lane got the turn");
        assert!(turn_rows(&pool).await.is_empty(), "the holder's own pane-1 lane did not");

        let anonymous = apply_observation(None, &hosts, observation.clone()).await.unwrap_err();
        assert_eq!(anonymous.code, "FORBIDDEN");
        let unpaired = apply_observation(Some("mach-z"), &hosts, observation).await.unwrap_err();
        assert_eq!(unpaired.code, "NOT_FOUND");
        assert_eq!(remote_rows().await, 1);
        assert!(turn_rows(&pool).await.is_empty());
        slot_set(&SUPERVISOR_VIEW, None);
        slot_set(&SUPERVISOR_LAUNCH, None);
    }

    /// Pane ids are only unique per machine: a standby's keystrokes and relayed input land on
    /// the lane bound to that pane on the standby's paired host, never on the holder's own lane
    /// with the same pane id, and a pane of another host records nothing.
    #[tokio::test]
    async fn forwarded_keystrokes_and_input_match_the_lane_of_the_senders_host() {
        let pool = lane_pool().await;
        let host_a = observer_host(&[paired_host("mach-a")], "mach-a").unwrap();
        ferryx_hub::lanes::state::insert_lane(&pool, "remote-ledger", "Remote", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        ferryx_hub::lanes::state::set_pane(&pool, "remote-ledger", "pane-1").await.unwrap();
        ferryx_hub::lanes::state::set_host(&pool, "remote-ledger", &host_a).await.unwrap();
        let remote_rows = || {
            let pool = pool.clone();
            async move { ferryx_hub::goals::turns::turns_of(&pool, "remote-ledger").await.unwrap().len() }
        };

        let applied = apply_observation_to(
            &pool,
            &host_a,
            json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 7_000_000_u64}),
        )
        .await
        .unwrap();
        assert_eq!(applied["recorded"], true);
        assert_eq!(remote_rows().await, 1, "the sender's lane got the note");
        assert!(turn_rows(&pool).await.is_empty(), "the holder's own pane-1 lane did not");

        let op = AgentControlOp::Send {
            session_id: "pane-1".into(),
            text: "please also fix the docs".into(),
            request_id: Some("lane-ledger-owner-msg9".into()),
        };
        let applied = apply_observation_to(&pool, &host_a, json!({"kind": "agentControlInput", "op": op}))
            .await
            .unwrap();
        assert_eq!(applied["recorded"], true);
        assert_eq!(remote_rows().await, 2);
        assert!(turn_rows(&pool).await.is_empty());

        let elsewhere = observer_host(&[paired_host("mach-c")], "mach-c").unwrap();
        let applied = apply_observation_to(
            &pool,
            &elsewhere,
            json!({"kind": "keystrokes", "sessionId": "pane-1", "nowMs": 7_000_000_u64}),
        )
        .await
        .unwrap();
        assert_eq!(applied["recorded"], false, "pane-1 of another host is no lane here");
        assert_eq!(remote_rows().await, 2);
        assert!(turn_rows(&pool).await.is_empty());
    }

    /// A forwarded worker report matches the goal bound under the sender's paired host key.
    #[tokio::test]
    async fn a_forwarded_worker_report_matches_the_binding_under_the_senders_host_key() {
        use ferryx_hub::supervisor as sv;
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let host_a = observer_host(&[paired_host("mach-a")], "mach-a").unwrap();
        let owner = "desktop:qa-owner";
        let (identity, project, _) =
            sv::provision_owner(&pool, owner, "qa", "github.com/example/qa", &host_a, "/qa/repo/.git")
                .await
                .unwrap();
        let request = sv::AdmitRequest {
            supervisor_id: identity.supervisor_id.clone(),
            owner_principal: owner.into(),
            source_adapter: sv::ChannelProvider::Desktop,
            source_message_id: "qa-remote-1".into(),
            body: "Create result.txt containing READY.".into(),
            project_id: project.project_id.clone(),
            channel_binding_id: None,
            target: sv::ExecutionTarget { kind: sv::ExecutionKind::Pty, host_id: host_a.clone() },
            title: "Write result.txt".into(),
            cwd: "/qa/repo".into(),
            instruction: "Create result.txt containing READY.".into(),
            requirements: vec![ferryx_hub::goals::contract::RequirementSpec {
                id: "r1".into(),
                text: "result.txt contains READY".into(),
                verifier: "verify.sh exits 0".into(),
            }],
            mode: ferryx_hub::goals::GoalMode::Full,
            turn_limit: sv::DEFAULT_TURN_LIMIT,
            operation_grant: Vec::new(),
        };
        let goal_id = sv::admit_request(&pool, &ferryx_hub::supervisor::SupervisorRuntime::new(), &request).await.unwrap().receipt.goal_id;
        sv::attach_session(&pool, &goal_id, 1, "pane-remote").await.unwrap();
        let report = json!({"kind": "workerReport", "sessionId": "pane-remote", "eventId": "r-1", "body": "progress"});

        let applied = apply_observation_to(&pool, &host_a, report.clone()).await.unwrap();
        assert_eq!(applied["ok"], true);
        assert_eq!(applied["goalId"], goal_id.as_str());
        let bare_machine = apply_observation_to(&pool, "mach-a", report).await.unwrap_err();
        assert_eq!(bare_machine.code, "NOT_FOUND", "the bare machine id binds nothing");
    }

    /// `hub status` names the pairing next to `holderPaired`, and the stderr hint carries it.
    #[tokio::test]
    async fn hub_status_reports_the_holder_pairing_state() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let live = ferryx_hub::control::LiveHub {
            lease: Some(lease_status(Some(&FakeLease::new(false, false) as &dyn LeaseGate))),
            ..Default::default()
        };
        let report = with_holder_pairing(ferryx_hub::control::status_report(&pool, &live).await, "not paired to holder", None);
        assert_eq!(report["supervisor_lease"]["holderPairing"], "not paired to holder");
        assert!(report["supervisor_lease"].get("holderPairingReason").is_none());
        assert!(report["supervisor_lease"]["holderPaired"].is_boolean());
        assert!(report["supervisor_lease"]["observeDropped"].is_u64());
        let hint = status_hint_line(ferryx_hub::control::ControlOp::Status, &report.to_string()).unwrap();
        assert!(hint.ends_with("holder pairing: not paired to holder"), "{hint}");

        let report = with_holder_pairing(
            ferryx_hub::control::status_report(&pool, &live).await,
            "not paired to holder",
            Some(holder_link::NEEDS_LOGIN_REASON),
        );
        assert_eq!(report["supervisor_lease"]["holderPairingReason"], holder_link::NEEDS_LOGIN_REASON);
        let hint = status_hint_line(ferryx_hub::control::ControlOp::Status, &report.to_string()).unwrap();
        assert!(hint.contains("ferryx account login"), "{hint}");
    }

    /// Telegram starts only with a bot token and the owner's numeric id; without a token it is
    /// off whatever else is set.
    #[test]
    fn the_telegram_connector_starts_only_with_a_token_and_an_owner() {
        assert_eq!(telegram_owner_to_serve(false, Some("42")), None);
        assert_eq!(telegram_owner_to_serve(false, None), None);
        assert_eq!(telegram_owner_to_serve(true, None), None);
        assert_eq!(telegram_owner_to_serve(true, Some("@owner")), None);
        assert_eq!(telegram_owner_to_serve(true, Some(" 42 ")).as_deref(), Some("42"));
    }

    /// `set-owner` writes the hub env file; the next generation reads it from disk, after the
    /// daemon environment and before the config the daemon opened with.
    #[test]
    fn the_telegram_owner_is_read_fresh_in_the_hub_config_order() {
        let file = std::collections::BTreeMap::from([(TELEGRAM_OWNER_KEY.to_owned(), "7".to_owned())]);
        let empty = std::collections::BTreeMap::new();
        assert_eq!(telegram_owner_now(Some("5".into()), &file, Some("9")).as_deref(), Some("5"));
        assert_eq!(telegram_owner_now(None, &file, Some("9")).as_deref(), Some("7"));
        assert_eq!(telegram_owner_now(Some("@me".into()), &empty, Some("9")).as_deref(), Some("9"));
        assert_eq!(telegram_owner_now(None, &empty, None), None);
    }

    /// `hub status` reports Telegram as not configured without a token, and raises no Telegram
    /// problem for it; a configured token is reported only by a build with the connector.
    #[cfg(unix)]
    #[tokio::test]
    async fn hub_status_reports_telegram_unconfigured_without_a_token() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let config = HubConfig::default();
        let setup = TelegramSetup { token: false, owner: Some("42".into()) };
        let live = live_hub(true, &config, ferryx_hub::control::LiveLease::default(), &setup);
        assert!(!live.telegram_configured);
        assert!(live.telegram_owner);
        let report = ferryx_hub::control::status_report(&pool, &live).await;
        assert_eq!(report["telegram"]["configured"], false, "{report}");
        assert_eq!(report["telegram"]["uncertain_outbox"], 0);
        assert!(!report["problems"].to_string().to_lowercase().contains("telegram"), "{report}");
        let with_token = live_hub(
            true,
            &HubConfig::default(),
            ferryx_hub::control::LiveLease::default(),
            &TelegramSetup { token: true, owner: None },
        );
        assert_eq!(with_token.telegram_configured, cfg!(feature = "hub-telegram"));
        assert!(!with_token.telegram_owner);
        assert_eq!(with_token.telegram.is_some(), cfg!(feature = "hub-telegram"));
    }

    /// The app's snapshot carries no Telegram object without a token; with one it shows the
    /// connector state and the held-row count (counted by the hub crate's tests).
    #[tokio::test]
    async fn the_snapshot_shows_telegram_only_when_a_token_is_set() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let off = TelegramSetup { token: false, owner: Some("42".into()) };
        assert!(snapshot_telegram(&pool, &off).await.is_null());
        let shown = snapshot_telegram(&pool, &TelegramSetup { token: true, owner: None }).await;
        assert_eq!(shown["configured"], true);
        assert_eq!(shown["owner"], false);
        assert_eq!(shown["uncertainOutbox"], 0);
        assert!(shown["running"].is_boolean() && shown["owner"].is_boolean(), "{shown}");
        assert!(shown["conflict"].is_null() || shown["conflict"].is_string());
    }

    /// `ferryx hub telegram set-token` stores only a bot-token-shaped value, in the private hub
    /// secret file, and never quotes it in an error; `set-owner` takes only a numeric id.
    #[test]
    fn telegram_setup_stores_the_token_as_a_hub_secret_and_the_owner_in_the_env_file() {
        let home = tempfile::tempdir().unwrap();
        let fake = "123456:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        for bad in ["", "   ", "4242", "123:short-secret-value!"] {
            let error = store_telegram_token(bad, home.path()).unwrap_err();
            if !bad.trim().is_empty() {
                assert!(!error.contains(bad.trim()), "the error quotes the value: {error}");
            }
        }
        assert!(!home.path().join(".ferryx/hub/secrets/telegram-bot-token").exists());
        let path = store_telegram_token(&format!(" {fake}\n"), home.path()).unwrap();
        assert_eq!(path, home.path().join(".ferryx/hub/secrets/telegram-bot-token"));
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), fake);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(telegram_owner_entries("@owner", false).is_err());
        assert_eq!(
            telegram_owner_entries(" 42 ", false).unwrap(),
            std::collections::BTreeMap::from([("FERRYX_HUB_TELEGRAM_OWNER".to_owned(), "42".to_owned())])
        );
        let home_entries = telegram_owner_entries("42", true).unwrap();
        assert_eq!(home_entries["OMON_HOME_PLATFORM"], "telegram");
    }

    /// The production Slack and Discord spawns wait out the lease's takeover wait before their
    /// task runs.
    #[tokio::test(start_paused = true)]
    async fn the_slack_spawn_waits_out_the_takeover_before_connecting() {
        struct Takeover;
        #[async_trait]
        impl LeaseGate for Takeover {
            fn allows_hub(&self) -> bool {
                true
            }
            fn current_role(&self) -> Role {
                Role::Holder { fence: 8 }
            }
            async fn try_acquire(&self) -> Option<Role> {
                Some(self.current_role())
            }
            fn takeover_wait(&self) -> std::time::Duration {
                std::time::Duration::from_secs(95)
            }
        }
        set_lease_gate(Some(Arc::new(Takeover) as Arc<dyn LeaseGate>));
        let started = tokio::time::Instant::now();
        let slack = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let discord = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (slack_flag, discord_flag) = (Arc::clone(&slack), Arc::clone(&discord));
        let slack_task = spawn_after_takeover(async move {
            slack_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            tokio::time::Instant::now()
        });
        let discord_task = spawn_discord_gateway(async move {
            discord_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            tokio::time::Instant::now()
        });
        let telegram = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let telegram_flag = Arc::clone(&telegram);
        let telegram_task = spawn_telegram_poller(async move {
            telegram_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            tokio::time::Instant::now()
        });
        set_lease_gate(None);
        tokio::time::sleep(std::time::Duration::from_secs(94)).await;
        assert!(!slack.load(std::sync::atomic::Ordering::SeqCst), "slack connected before the old deadline");
        assert!(!discord.load(std::sync::atomic::Ordering::SeqCst), "discord connected before the old deadline");
        assert!(!telegram.load(std::sync::atomic::Ordering::SeqCst), "telegram polled before the old deadline");
        for (name, task) in [("slack", slack_task), ("discord", discord_task), ("telegram", telegram_task)] {
            let at = task.await.unwrap();
            assert!(at - started >= std::time::Duration::from_secs(95), "{name} connected after {:?}", at - started);
        }
    }

    /// `ferryx-cli mcp` fails closed: with a lease client configured, an unanswered role
    /// refuses supervisor state; without one it serves as before.
    #[test]
    fn the_mcp_role_fails_closed_when_a_leased_daemon_cannot_answer() {
        let refused = mcp_refusal(None, true).expect("a leased machine refuses");
        assert_eq!(refused.code, "SUPERVISOR_UNAVAILABLE");
        assert!(mcp_refusal(None, false).is_none(), "an unleased hub serves as before");
        let standby = json!({"standby": true, "holderMachineId": "mach-b", "holderLabel": "Laptop B"});
        assert_eq!(mcp_refusal(Some(&standby), true).unwrap().code, ferryx_hub::holder::SUPERVISOR_STANDBY);
        assert!(mcp_refusal(Some(&json!({"standby": false})), true).is_none());
    }

    /// The role `ferryx-cli mcp` asks the daemon for reports a standby with its holder, so the
    /// MCP process refuses supervisor writes there; a daemon without a lease client serves.
    #[test]
    fn a_standby_daemon_reports_its_role_so_mcp_refuses_writes() {
        stand_by_for_test(Some(("mach-b", "Laptop B")));
        let standby = supervisor_role();
        stand_by_for_test(None);
        let serving = supervisor_role();

        assert_eq!(standby["standby"], json!(true), "{standby}");
        assert_eq!(standby["holderMachineId"], json!("mach-b"));
        let refused = mcp_refusal(Some(&standby), true).expect("a standby refuses MCP supervisor writes");
        assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_STANDBY);
        assert_eq!(refused.holder, Some((Some("mach-b".to_owned()), Some("Laptop B".to_owned()))));
        assert_eq!(serving["standby"], json!(false), "{serving}");
        assert!(mcp_refusal(Some(&serving), true).is_none(), "a serving daemon lets MCP write");
    }

    /// The role is re-read while `ferryx-cli mcp` serves: a takeover elsewhere refuses with
    /// the new holder on the next check, and a process that started on standby never serves
    /// its empty store.
    #[tokio::test(start_paused = true)]
    async fn the_mcp_role_is_rechecked_while_serving() {
        type Seen = Arc<std::sync::Mutex<Vec<Option<String>>>>;
        let follow = |started_on_standby: bool, answers: Vec<Option<Value>>| {
            let seen: Seen = Arc::default();
            let record = Arc::clone(&seen);
            let answers = Arc::new(std::sync::Mutex::new(answers.into_iter()));
            let task = tokio::spawn(follow_mcp_role(
                started_on_standby,
                true,
                move || {
                    let next = answers.lock().unwrap().next().flatten();
                    async move { next }
                },
                move |refusal: Option<ferryx_hub::supervisor::request::RequestFailure>| {
                    record.lock().unwrap().push(refusal.map(|refusal| refusal.code));
                },
            ));
            (seen, task)
        };
        let serving = json!({"standby": false});
        let standby = json!({"standby": true, "holderMachineId": "mach-b", "holderLabel": "Laptop B"});

        let (seen, task) = follow(false, vec![Some(serving.clone()), Some(standby.clone()), None]);
        tokio::time::sleep(MCP_ROLE_RECHECK * 3 + std::time::Duration::from_millis(1)).await;
        task.abort();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![None, Some("SUPERVISOR_STANDBY".to_owned()), Some("SUPERVISOR_UNAVAILABLE".to_owned())]
        );

        let (seen, task) = follow(true, vec![Some(serving)]);
        tokio::time::sleep(MCP_ROLE_RECHECK + std::time::Duration::from_millis(1)).await;
        task.abort();
        assert_eq!(*seen.lock().unwrap(), vec![Some("SUPERVISOR_UNAVAILABLE".to_owned())]);
    }

    #[tokio::test(start_paused = true)]
    async fn follow_mcp_role_skips_unchanged_updates_and_slows_when_unleased() {
        let serving = json!({"standby": false});
        let standby = json!({"standby": true, "holderMachineId": "mach-b", "holderLabel": "Laptop B"});
        let answers = Arc::new(std::sync::Mutex::new(
            vec![
                Some(serving.clone()),
                Some(serving.clone()),
                Some(serving.clone()),
                Some(standby.clone()),
                Some(standby),
            ]
            .into_iter(),
        ));
        let seen: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::default();
        let record = Arc::clone(&seen);
        let task = tokio::spawn(follow_mcp_role(
            false,
            true,
            move || {
                let next = answers.lock().unwrap().next().flatten();
                async move { next }
            },
            move |refusal| {
                record.lock().unwrap().push(refusal.map(|r| r.code));
            },
        ));
        tokio::time::sleep(MCP_ROLE_RECHECK * 5 + std::time::Duration::from_millis(1)).await;
        task.abort();
        // Five ticks with only one state transition produce two `set` calls, not five.
        assert_eq!(*seen.lock().unwrap(), vec![None, Some("SUPERVISOR_STANDBY".to_owned())]);

        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let poll_counter = Arc::clone(&polls);
        let unleased = tokio::spawn(follow_mcp_role(
            false,
            false,
            move || {
                poll_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let serving = serving.clone();
                async move { Some(serving) }
            },
            |_| {},
        ));
        tokio::time::sleep(MCP_ROLE_RECHECK * 3).await;
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
        tokio::time::sleep(MCP_ROLE_RECHECK_UNLEASED).await;
        unleased.abort();
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_supervisor_goal_send_records_a_supervisor_proposal() {
        let pool = lane_pool().await;
        let op = AgentControlOp::Send {
            session_id: "pane-1".into(),
            text: "run the tests".into(),
            request_id: Some("hub-goal-ledger-1".into()),
        };
        assert!(record_control_turn(&pool, &op).await.unwrap());
        let auto = AgentControlOp::Send {
            session_id: "pane-1".into(),
            text: "1".into(),
            request_id: Some("hub-auto-prompt-3".into()),
        };
        assert!(!record_control_turn(&pool, &auto).await.unwrap());
        assert_eq!(
            turn_rows(&pool).await,
            vec![("supervisor_proposal".to_owned(), Some("run the tests".to_owned()))]
        );
    }

    #[test]
    fn claude_and_codex_history_parsers_feed_the_hub_transcript() {
        let claude = history_lines("claude", "");
        assert!(claude.is_empty());
        let codex = history_lines("codex", "");
        assert!(codex.is_empty());
    }

    #[test]
    fn an_answer_op_keeps_the_callers_request_id() {
        let op = AgentOp::Answer {
            session_id: "pane".into(),
            prompt_id: "prompt".into(),
            screen_revision: "rev".into(),
            answer: json!({"optionIndex": 0}),
            request_id: "slack-approval-prompt".into(),
        };
        let mapped = to_agent_control_op(&op).unwrap();
        match mapped {
            AgentControlOp::Answer { request_id, screen_revision, answer, .. } => {
                assert_eq!(request_id.as_deref(), Some("slack-approval-prompt"));
                assert_eq!(screen_revision, "rev");
                assert_eq!(answer.option_index, Some(0));
            }
            other => panic!("expected an answer, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_engine_action_without_an_installed_engine_is_mhc_not_running() {
        use crate::daemon::protocol::SupervisorEngineAction as Action;
        assert_eq!(SUPERVISOR_ENGINE_CAPABILITY, "supervisorEngineV1");
        for action in [
            Action::Status,
            Action::Assess { prompt: "grade this".into() },
            Action::AssessGoal { goal_id: "g-1".into() },
        ] {
            let refused = engine_view(None, None, None, action).await.unwrap_err();
            assert_eq!(refused.code(), "MHC_NOT_RUNNING");
            assert!(refused.to_string().starts_with("MHC_NOT_RUNNING:"), "{refused}");
        }
        assert_eq!(SupervisorEngineError::Unavailable.code(), "SUPERVISOR_UNAVAILABLE");
    }

    use crate::daemon::supervisor_lease_role::Role;

    /// A lease client stub: whether the hub may run now, and what an acquire turns it into.
    struct FakeLease {
        allows: std::sync::atomic::AtomicBool,
        acquire_grants: bool,
        acquires: std::sync::atomic::AtomicUsize,
    }

    impl FakeLease {
        fn new(allows: bool, acquire_grants: bool) -> Self {
            Self {
                allows: std::sync::atomic::AtomicBool::new(allows),
                acquire_grants,
                acquires: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    fn held_by_b() -> Role {
        Role::Standby {
            holder_machine_id: Some("mach-b".into()),
            holder_label: Some("Laptop B".into()),
            fence: Some(7),
        }
    }

    #[async_trait]
    impl LeaseGate for FakeLease {
        fn allows_hub(&self) -> bool {
            self.allows.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn current_role(&self) -> Role {
            if self.allows_hub() { Role::Holder { fence: 7 } } else { held_by_b() }
        }

        async fn try_acquire(&self) -> Option<Role> {
            self.acquires.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.acquire_grants {
                self.allows.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Some(self.current_role())
        }
    }

    /// One generation task that never ends on its own; the receiver errors once it is aborted.
    fn pending_generation() -> (Generation, tokio::sync::oneshot::Receiver<()>) {
        let (alive, ended) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _alive = alive;
            std::future::pending::<()>().await;
        });
        (
            Generation {
                tasks: vec![task],
                mhc_supervisor: None,
                supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
                installed: Default::default(),
            },
            ended,
        )
    }

    /// Stands in for `open_generation` (stored replies, supervisor pane, then the tasks):
    /// counts how often a start reached it.
    async fn counting_spawn(calls: &std::sync::atomic::AtomicUsize) -> Generation {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Generation {
            tasks: Vec::new(),
            mhc_supervisor: None,
            supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
            installed: Default::default(),
        }
    }

    /// A parked daemon reads the persisted stop on a connection it closes again, and never
    /// creates a hub database to do it.
    #[tokio::test]
    async fn the_stored_stop_is_read_without_opening_the_hub() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("hub.sqlite");
        assert!(stored_stop(&database).await, "no database is a fresh install, stopped");
        assert!(!database.exists(), "reading the flag created no database");
        let pool = ferryx_hub::storage::connect(&database).await.unwrap();
        ferryx_hub::control::clear_stopped(&pool).await.unwrap();
        assert!(!stored_stop(&database).await, "hub start persisted");
        ferryx_hub::control::mark_stopped(&pool).await.unwrap();
        assert!(stored_stop(&database).await, "hub stop persisted");
        ferryx_hub::storage::close_fully(&pool).await;
    }

    #[test]
    fn only_an_enrolled_machine_that_may_share_its_account_follows_a_holder() {
        use crate::daemon::supervisor_lease_role::PersistedLease;
        let alone = PersistedLease { account_machine_count: Some(1), ..PersistedLease::default() };
        let shared = PersistedLease { account_machine_count: Some(2), ..PersistedLease::default() };
        assert!(!follows_holder(&BootLeaseFacts { enrolled: false, persisted: Some(shared.clone()) }));
        assert!(!follows_holder(&BootLeaseFacts { enrolled: true, persisted: Some(alone) }));
        assert!(follows_holder(&BootLeaseFacts { enrolled: true, persisted: Some(shared) }));
        assert!(follows_holder(&BootLeaseFacts { enrolled: true, persisted: None }), "unknown account size");
    }

    /// An opener that counts its calls and publishes `launch` as the open hub.
    fn counting_open(
        launch: &HubLaunch,
        opens: &Arc<std::sync::atomic::AtomicUsize>,
        result: Result<(), String>,
    ) -> impl FnOnce(Arc<DaemonServer>, HubConfig) -> std::future::Ready<Result<(), String>> {
        let (launch, opens) = (launch.clone(), Arc::clone(opens));
        move |_server, _config| {
            opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if result.is_ok() {
                publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));
            }
            std::future::ready(result)
        }
    }

    fn inputs_of(launch: &HubLaunch) -> HubInputs {
        HubInputs { server: Arc::clone(&launch.server), config: launch.config.clone() }
    }

    /// The boot race: a supervisor surface that arrives while the boot still reads its lease
    /// facts sees the hub parked, but waits behind the boot decision and finds the hub open, so
    /// the hub (its publisher and lease client) is opened exactly once.
    #[tokio::test]
    async fn a_surface_during_the_boot_decision_never_opens_the_hub_a_second_time() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let effects = CountingEffects::new();
        let (launch, _control) = test_launch(pool, HubConfig::default(), &effects);
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reading = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        // A stopped hub on an enrolled machine that may share its account opens at boot.
        let facts = {
            let (reading, release) = (Arc::clone(&reading), Arc::clone(&release));
            move || async move {
                reading.notify_one();
                release.notified().await;
                BootLeaseFacts { enrolled: true, persisted: None }
            }
        };
        let booting = tokio::spawn(boot(inputs_of(&launch), true, facts, counting_open(&launch, &opens, Ok(()))));
        reading.notified().await;
        assert!(hub_parked(), "the window: the inputs are published and no hub is open yet");
        let surface = tokio::spawn(ensure_open_with(false, counting_open(&launch, &opens, Ok(()))));
        // One turn of this (current-thread) runtime lets the surface reach the transition lock.
        tokio::task::yield_now().await;
        assert!(!surface.is_finished(), "the surface waits for the boot decision");
        release.notify_one();
        booting.await.unwrap().unwrap();
        surface.await.unwrap();
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 1, "the hub was opened once");
        assert!(supervisor_view().is_some() && !hub_parked());
        slot_set(&SUPERVISOR_VIEW, None);
        slot_set(&SUPERVISOR_LAUNCH, None);
        slot_set(&HUB_INPUTS, None);
    }

    /// A parked hub whose open failed is not reopened by every GUI poll: surfaces wait out
    /// [`OPEN_RETRY_AFTER`], while `hub start` retries at once. The clock stays real (a paused
    /// clock times out the in-memory pool's acquire); the backoff is passed by backdating the
    /// recorded failure.
    #[tokio::test]
    async fn a_failed_open_is_retried_by_surfaces_only_after_the_backoff() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let effects = CountingEffects::new();
        let (launch, _control) = test_launch(pool, HubConfig::default(), &effects);
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        slot_set(&HUB_INPUTS, Some(inputs_of(&launch)));
        let count = || opens.load(std::sync::atomic::Ordering::SeqCst);
        ensure_open_with(false, counting_open(&launch, &opens, Err("broken".into()))).await;
        assert_eq!(count(), 1);
        ensure_open_with(false, counting_open(&launch, &opens, Err("broken".into()))).await;
        assert_eq!(count(), 1, "a poll right after the failure does not open again");
        ensure_open_with(true, counting_open(&launch, &opens, Err("broken".into()))).await;
        assert_eq!(count(), 2, "hub start retries at once");
        slot_set(&OPEN_FAILED_AT, Some(tokio::time::Instant::now() - OPEN_RETRY_AFTER));
        ensure_open_with(false, counting_open(&launch, &opens, Ok(()))).await;
        assert_eq!(count(), 3, "after the backoff a surface opens it");
        assert!(slot_get(&OPEN_FAILED_AT).is_none() && !hub_parked());
        slot_set(&SUPERVISOR_VIEW, None);
        slot_set(&SUPERVISOR_LAUNCH, None);
        slot_set(&HUB_INPUTS, None);
    }

    /// Without a `start`, nothing is parked: the surfaces answer as before (no hub here).
    #[tokio::test]
    async fn a_daemon_that_never_started_the_hub_parks_nothing() {
        assert!(!hub_parked());
        ensure_open().await;
        assert!(supervisor_view().is_none());
        assert!(!supervisor_available());
    }

    #[tokio::test]
    async fn a_start_on_standby_is_refused_with_the_holder_and_spawns_nothing() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::mark_stopped(&pool).await.unwrap();
        let running = tokio::sync::Mutex::new(None);
        let lease = FakeLease::new(false, false);
        let calls = std::sync::atomic::AtomicUsize::new(0);

        let refused = gated_start(&running, &pool, Some(&lease as &dyn LeaseGate), || counting_spawn(&calls)).await.unwrap_err();

        assert!(
            matches!(&refused, HubStartError::Standby { holder_machine_id, holder_label }
                if holder_machine_id.as_deref() == Some("mach-b") && holder_label.as_deref() == Some("Laptop B")),
            "{refused:?}"
        );
        assert_eq!(lease.acquires.load(std::sync::atomic::Ordering::SeqCst), 1, "asked for the lease once, unforced");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "no replies flushed, no pane, no tasks");
        assert!(running.lock().await.is_none());
        assert_eq!(HUB_TASKS.live(), 0);
        assert!(ferryx_hub::control::is_stopped(&pool).await.unwrap(), "a refused start writes nothing");
        assert_eq!(
            standby_reply(&refused),
            json!({"status": "standby", "op": "start", "holder": "Laptop B"})
        );
        assert!(!ferryx_hub::control::reply_ok(&standby_reply(&refused).to_string()), "the CLI exits non-zero");
    }

    /// `ferryx-cli mcp` reads the daemon's role before it opens the hub database: a standby
    /// answer becomes SUPERVISOR_STANDBY naming the holder; a serving or older daemon none.
    #[test]
    fn the_mcp_role_answer_on_standby_refuses_with_the_holder() {
        let refused = mcp_role_refusal(&json!({"standby": true, "holderMachineId": "mach-b", "holderLabel": "Laptop B"}))
            .expect("standby refuses");
        assert_eq!(refused.code, ferryx_hub::holder::SUPERVISOR_STANDBY);
        assert_eq!(refused.holder, Some((Some("mach-b".into()), Some("Laptop B".into()))));
        assert!(mcp_role_refusal(&json!({"standby": false})).is_none());
        assert!(mcp_role_refusal(&json!({})).is_none(), "an older daemon serves as before");
    }

    /// The lease is re-read at use: one installed predicate flips every gate.
    #[tokio::test]
    async fn the_installed_holder_gate_follows_the_lease_now() {
        let lease = Arc::new(FakeLease::new(false, false));
        let gate: Arc<dyn LeaseGate> = lease.clone();
        let predicate: ferryx_hub::holder::HolderGate = Arc::new(move || gate.may_act_now());
        let flag = Arc::clone(&lease);
        ferryx_hub::holder::scope(predicate, async move {
            assert!(!ferryx_hub::holder::is_holder_now());
            flag.allows.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(ferryx_hub::holder::is_holder_now());
        })
        .await;
    }

    /// A standby that has known no holder for `unknown_for`.
    struct NoHolder {
        unknown_for: std::time::Duration,
    }

    #[async_trait]
    impl LeaseGate for NoHolder {
        fn allows_hub(&self) -> bool {
            false
        }

        fn current_role(&self) -> Role {
            Role::standby_unknown()
        }

        async fn try_acquire(&self) -> Option<Role> {
            Some(Role::standby_unknown())
        }

        fn no_holder_for(&self) -> Option<std::time::Duration> {
            Some(self.unknown_for)
        }
    }

    #[test]
    fn the_lease_status_reports_the_holder_and_the_standby_role() {
        let holder = lease_status(Some(&FakeLease::new(true, false) as &dyn LeaseGate));
        let wire = serde_json::to_value(&holder).unwrap();
        assert_eq!(wire["role"], "holder");
        assert_eq!(wire["fence"], 7);
        assert_eq!(wire["leaseExpiresIn"], 0, "the fake holds no expiring grant");
        assert!(wire["holderMachineId"].is_null());

        let standby = lease_status(Some(&FakeLease::new(false, false) as &dyn LeaseGate));
        let wire = serde_json::to_value(&standby).unwrap();
        assert_eq!(wire["role"], "standby");
        assert_eq!(wire["holderMachineId"], "mach-b");
        assert_eq!(wire["holderLabel"], "Laptop B");
        assert_eq!(wire["fence"], 7);
        assert!(wire["holderPaired"].is_boolean());
        assert!(wire["observeDropped"].is_u64());
        assert!(!standby.no_holder_past_ttl);
        for absent in ["checkpointId", "checkpointAge", "promotionBlockReason", "adoptable"] {
            assert!(wire.get(absent).is_none(), "{absent} in {wire}");
        }

        let unleased = lease_status(None);
        assert_eq!(unleased.role, ferryx_hub::control::LeaseRole::Holder, "no lease client runs the hub");
        assert_eq!(unleased.fence, 0);
    }

    /// The status `adoptable` field carries the archived goals the owner can adopt, pinned
    /// to its wire fields, and is absent when there are none.
    #[test]
    fn the_lease_status_reports_the_adoptable_archived_goals() {
        let none = ferryx_hub::control::LiveLease { adoptable: status_adoptable(Vec::new()), ..Default::default() };
        let wire = serde_json::to_value(&none).unwrap();
        assert!(wire.get("adoptable").is_none(), "{wire}");

        let goal = ferryx_hub::adoption::AdoptableGoal {
            goal_id: "goal-1".into(),
            title: "Ship it".into(),
            from_machine: "mach-a".into(),
            supervisor_id: "sup-1".into(),
            project_name: "ferryx".into(),
            run_state: "running".into(),
        };
        let some = ferryx_hub::control::LiveLease { adoptable: status_adoptable(vec![goal]), ..Default::default() };
        let wire = serde_json::to_value(&some).unwrap();
        assert_eq!(
            wire["adoptable"],
            json!([{"goalId": "goal-1", "title": "Ship it", "supervisorId": "sup-1", "fromMachine": "mach-a"}])
        );
    }

    /// A standby with a recorded checkpoint reports its id, its age and why it does not
    /// take over, in the status and snapshot wire shape.
    #[test]
    fn a_standby_status_reports_its_checkpoint_and_the_promotion_block() {
        use crate::supervisor_checkpoint::{CheckpointState, LeaseRefusal, StoredCheckpoint};
        let have = "a".repeat(64);
        let expected = "b".repeat(64);
        let checkpoints = CheckpointState::default();
        checkpoints.set_local(Some(StoredCheckpoint { id: have.clone(), at: 1_000, pulled: true }));
        checkpoints.note_refusal(Some(LeaseRefusal {
            code: crate::daemon::supervisor_lease_role::LEASE_CHECKPOINT_MISMATCH.to_owned(),
            expected_checkpoint: Some(expected.clone()),
            holder_machine_id: None,
            holder_label: None,
        }));
        let standby = FakeLease::new(false, false);

        let stale = lease_status_with(Some(&standby as &dyn LeaseGate), checkpoints.status(1_090));
        let wire = serde_json::to_value(&stale).unwrap();
        assert_eq!(wire["role"], "standby");
        assert_eq!(wire["checkpointId"], have.as_str());
        assert_eq!(wire["checkpointAge"], 90);
        assert_eq!(wire["promotionBlockReason"]["code"], "CHECKPOINT_STALE");
        let message = wire["promotionBlockReason"]["message"].as_str().unwrap();
        assert!(message.contains(&expected), "{message}");
        assert_eq!(wire["promotionBlockReason"].as_object().unwrap().len(), 2, "{wire}");

        checkpoints.set_hub_stopped(true);
        let stopped = lease_status_with(Some(&standby as &dyn LeaseGate), checkpoints.status(1_090));
        let wire = serde_json::to_value(&stopped).unwrap();
        assert_eq!(wire["promotionBlockReason"]["code"], "HUB_STOPPED");
        assert_eq!(wire["checkpointId"], have.as_str());

        let nothing = lease_status_with(Some(&standby as &dyn LeaseGate), CheckpointState::default().status(1_090));
        let wire = serde_json::to_value(&nothing).unwrap();
        for absent in ["checkpointId", "checkpointAge", "promotionBlockReason"] {
            assert!(wire.get(absent).is_none(), "{absent} in {wire}");
        }
    }

    /// A standby is healthy; one that has known no holder for longer than the TTL is not.
    #[tokio::test]
    async fn a_standby_status_is_healthy_until_no_holder_is_known_past_the_ttl() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let ttl = std::time::Duration::from_secs(crate::account::supervisor_lease::TTL_SECS);
        let live = |lease: ferryx_hub::control::LiveLease| ferryx_hub::control::LiveHub {
            lease: Some(lease),
            ..Default::default()
        };

        let known = ferryx_hub::control::status_report(
            &pool,
            &live(lease_status(Some(&FakeLease::new(false, false) as &dyn LeaseGate))),
        )
        .await;
        assert_eq!(known["healthy"], true, "{known}");
        assert_eq!(known["supervisor_lease"]["role"], "standby");
        let hint = status_hint_line(ferryx_hub::control::ControlOp::Status, &known.to_string()).unwrap();
        assert!(hint.starts_with("status_hint ") && hint.contains("Laptop B"), "{hint}");
        assert!(status_hint_line(ferryx_hub::control::ControlOp::Start, &known.to_string()).is_none());

        let at_ttl = lease_status(Some(&NoHolder { unknown_for: ttl } as &dyn LeaseGate));
        assert!(!at_ttl.no_holder_past_ttl);
        let past = ferryx_hub::control::status_report(
            &pool,
            &live(lease_status(Some(&NoHolder { unknown_for: ttl + std::time::Duration::from_secs(1) } as &dyn LeaseGate))),
        )
        .await;
        assert_eq!(past["healthy"], false);
        assert_eq!(past["problems"], json!(["no supervisor holds the lease"]));
    }

    /// The snapshot the desktop IPC and the phone API both serve carries the lease fields.
    #[tokio::test]
    async fn the_supervisor_snapshot_hub_reports_the_lease_role() {
        let server = DaemonServer::new();
        set_lease_gate(Some(Arc::new(FakeLease::new(false, false)) as Arc<dyn LeaseGate>));
        let standby = supervisor_snapshot(server.remote_state()).await;
        let hub = &standby["hub"];
        assert_eq!(hub["available"], false);
        assert_eq!(hub["role"], "standby");
        assert_eq!(hub["holderMachineId"], "mach-b");
        assert_eq!(hub["holderLabel"], "Laptop B");
        assert!(hub["holderPaired"].is_boolean());
        assert_eq!(hub["unmappedHosts"], json!([]));
        assert_eq!(hub["unreachableHosts"], json!([]));
        assert!(hub["observeDropped"].is_u64());
        assert!(hub["holderPairing"].is_string(), "the pairing state sits next to holderPaired");

        set_lease_gate(Some(Arc::new(FakeLease::new(true, false)) as Arc<dyn LeaseGate>));
        let holder = supervisor_snapshot(server.remote_state()).await;
        assert_eq!(holder["hub"]["role"], "holder");
        assert_eq!(holder["hub"]["fence"], 7);
        assert!(holder["hub"]["holderMachineId"].is_null());
        assert!(holder["hub"]["leaseExpiresIn"].is_u64());
        set_lease_gate(None);
    }

    #[tokio::test]
    async fn a_standby_start_that_wins_the_lease_runs_the_generation() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::mark_stopped(&pool).await.unwrap();
        let running = tokio::sync::Mutex::new(None);
        let lease = FakeLease::new(false, true);
        let calls = std::sync::atomic::AtomicUsize::new(0);

        let started = gated_start(&running, &pool, Some(&lease as &dyn LeaseGate), || counting_spawn(&calls)).await.unwrap();

        assert!(started);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(running.lock().await.is_some());
        assert!(!ferryx_hub::control::is_stopped(&pool).await.unwrap(), "start clears the owner's stop");
    }

    #[tokio::test]
    async fn an_unleased_daemon_starts_as_before() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let running = tokio::sync::Mutex::new(None);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert!(gated_start(&running, &pool, None, || counting_spawn(&calls)).await.unwrap());
        assert!(!gated_start(&running, &pool, None, || counting_spawn(&calls)).await.unwrap(), "already running");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A move whose export fails or whose release the relay does not acknowledge restarts the
    /// generation it stood down and reports the error; a released move leaves the slot empty.
    #[tokio::test(start_paused = true)]
    async fn a_failed_move_release_restarts_the_generation_and_a_released_one_does_not() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (export_ok, released, code) in [
            (false, true, Some("CHECKPOINT_EXPORT_FAILED")),
            (true, false, Some("SUPERVISOR_UNAVAILABLE")),
            (true, true, None),
        ] {
            let (generation, ended) = pending_generation();
            let running = tokio::sync::Mutex::new(Some(generation));
            let releases = AtomicUsize::new(0);
            let restarts = AtomicUsize::new(0);
            let result = release_generation_to(
                &running,
                || async move { if export_ok { Ok("c".repeat(64)) } else { Err("disk full".to_owned()) } },
                || {
                    releases.fetch_add(1, Ordering::SeqCst);
                    async move { released }
                },
                || {
                    restarts.fetch_add(1, Ordering::SeqCst);
                    async {
                        Some(Generation {
                            tasks: Vec::new(),
                            mhc_supervisor: None,
                            supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
                            installed: Default::default(),
                        })
                    }
                },
            )
            .await;

            assert!(ended.await.is_err(), "the generation was quiesced before the export");
            assert_eq!(result.as_ref().err().map(|error| error.code.as_str()), code);
            // No release is attempted without a published checkpoint.
            assert_eq!(releases.load(Ordering::SeqCst), usize::from(export_ok));
            let failed = code.is_some();
            assert_eq!(restarts.load(Ordering::SeqCst), usize::from(failed));
            assert_eq!(running.lock().await.is_some(), failed, "export_ok={export_ok} released={released}");
        }
    }

    /// A failed move with no generation running (owner stopped the hub) starts none.
    #[tokio::test(start_paused = true)]
    async fn a_failed_move_starts_no_generation_that_was_not_running() {
        let running = tokio::sync::Mutex::new(None);
        let result = release_generation_to(
            &running,
            || async { Ok("c".repeat(64)) },
            || async { false },
            || async {
                Some(Generation {
                    tasks: Vec::new(),
                    mhc_supervisor: None,
                    supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
                    installed: Default::default(),
                })
            },
        )
        .await;
        assert_eq!(result.err().map(|error| error.code), Some("SUPERVISOR_UNAVAILABLE".to_owned()));
        assert!(running.lock().await.is_none());
    }

    /// Not cfg(unix): the stand-down must stop the hub on Windows too.
    #[tokio::test]
    async fn losing_the_lease_aborts_the_generation_and_regaining_runs_it_again() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::clear_stopped(&pool).await.unwrap();
        let (generation, ended) = pending_generation();
        let running = Arc::new(tokio::sync::Mutex::new(Some(generation)));
        let (wanted, decisions) = tokio::sync::watch::channel(true);
        let (promoted_tx, mut promoted) = tokio::sync::mpsc::unbounded_channel::<()>();
        let follower = tokio::spawn(follow_lease(decisions, Arc::clone(&running), move || {
            let promoted_tx = promoted_tx.clone();
            async move {
                let _ = promoted_tx.send(());
                Some(Generation {
                    tasks: Vec::new(),
                    mhc_supervisor: None,
                    supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
                    installed: Default::default(),
                })
            }
        }));
        let limit = std::time::Duration::from_secs(10);

        wanted.send_replace(false);
        assert!(tokio::time::timeout(limit, ended).await.expect("bounded").is_err(), "the task was aborted");
        // The stand-down takes the generation out of the slot before it aborts the tasks.
        assert!(running.lock().await.is_none());
        assert!(!ferryx_hub::control::is_stopped(&pool).await.unwrap(), "lease loss leaves hub_stopped as it was");

        wanted.send_replace(true);
        tokio::time::timeout(limit, promoted.recv()).await.expect("bounded").expect("promoted");
        // The follower assigns the slot under the lock it held while promoting.
        assert!(running.lock().await.is_some(), "regaining the lease runs a generation again");
        follower.abort();
    }

    #[tokio::test]
    async fn a_staged_database_replaces_the_hub_database_on_promotion() {
        a_staged_database_case().await;
    }

    #[test]
    fn move_here_force_needs_the_explicit_confirm() {
        let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert_eq!(move_here_flags(&args(&[])), Ok((false, false, false)));
        assert_eq!(move_here_flags(&args(&["--force"])), Ok((true, false, false)), "force alone is not sent forced");
        assert_eq!(move_here_flags(&args(&["--force", "--confirm"])), Ok((true, true, false)));
        assert_eq!(
            move_here_flags(&args(&["--force", "--confirm", "--replace-local"])),
            Ok((true, true, true)),
            "replacing the local supervisor is its own explicit flag"
        );
        assert!(move_here_flags(&args(&["--confirm"])).is_err());
        assert!(move_here_flags(&args(&["--yes"])).is_err());
    }

    async fn a_staged_database_case() {
        use ferryx_hub::supervisor as sv;
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("hub.sqlite");
        let local = ferryx_hub::storage::connect(&database).await.unwrap();
        assert!(sv::identities(&local).await.unwrap().is_empty());
        let incoming = staged_database(&database).unwrap();
        let imported = ferryx_hub::storage::connect(&incoming).await.unwrap();
        sv::provision_owner(&imported, "slack:T1:U-owner", "ferryx", "github.com/example/ferryx", "host-b", "/repo/.git")
            .await
            .unwrap();
        ferryx_hub::storage::close_fully(&imported).await;

        assert!(close_for_staged_swap(&local, &database).await.unwrap());
        assert!(local.is_closed(), "the old pool is closed before the swap");
        assert!(!dir.path().join("hub.sqlite.incoming-wal").exists(), "the staged WAL was folded in");
        // The promotion reopens through the import's swap, as Hub::open does.
        let reopened = ferryx_hub::checkpoint_import::open_with_staged_swap(&database, 1_800_000_000)
            .await
            .unwrap();
        assert!(!incoming.exists());
        assert_eq!(sv::identities(&reopened).await.unwrap().len(), 1, "the imported supervisor is there");
        let backup = dir.path().join("hub.sqlite.pre-move-1800000000");
        assert!(backup.exists(), "the replaced database is kept as a pre-move backup");
        let kept = ferryx_hub::storage::connect(&backup).await.unwrap();
        assert!(sv::identities(&kept).await.unwrap().is_empty(), "the backup is the old database");
        kept.close().await;
        assert!(!close_for_staged_swap(&reopened, &database).await.unwrap(), "nothing staged: nothing swapped");
        assert!(!reopened.is_closed());
    }

    /// Counts what opening a generation did: stored replies flushed, panes launched,
    /// generations spawned (with the pool each one ran on).
    struct CountingEffects {
        flushes: std::sync::atomic::AtomicUsize,
        panes: std::sync::atomic::AtomicUsize,
        spawned: tokio::sync::watch::Sender<usize>,
        pools: std::sync::Mutex<Vec<ferryx_hub::goals::SqlitePool>>,
    }

    impl CountingEffects {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                flushes: std::sync::atomic::AtomicUsize::new(0),
                panes: std::sync::atomic::AtomicUsize::new(0),
                spawned: tokio::sync::watch::channel(0).0,
                pools: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn counts(&self) -> (usize, usize, usize) {
            (
                self.flushes.load(std::sync::atomic::Ordering::SeqCst),
                self.panes.load(std::sync::atomic::Ordering::SeqCst),
                *self.spawned.borrow(),
            )
        }
    }

    #[async_trait]
    impl GenerationEffects for CountingEffects {
        async fn flush_pending(&self, _pool: &ferryx_hub::goals::SqlitePool) {
            self.flushes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        async fn launch_pane(&self, _launch: &HubLaunch, _cwd: &str, _command: &[String]) {
            self.panes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        async fn spawn(&self, launch: &HubLaunch) -> Generation {
            self.pools.lock().unwrap().push(launch.hub.pool.clone());
            self.spawned.send_modify(|spawned| *spawned += 1);
            Generation {
                tasks: Vec::new(),
                mhc_supervisor: None,
                supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
                installed: Default::default(),
            }
        }
    }

    /// A launch over `pool` whose effects are counted and whose agent control records sends.
    fn test_launch(
        pool: ferryx_hub::goals::SqlitePool,
        config: HubConfig,
        effects: &Arc<CountingEffects>,
    ) -> (HubLaunch, Arc<ferryx_hub::agent_control::RecordingControl>) {
        let control = Arc::new(ferryx_hub::agent_control::RecordingControl::default());
        let hub = Hub::with_policy(
            pool,
            control.clone(),
            config.clone(),
            ferryx_hub::sessions::watch::NotifyPolicy::default(),
        );
        let launch = HubLaunch {
            server: Arc::new(DaemonServer::new()),
            config,
            hub,
            bridge: Arc::new(DaemonBridge::new(DaemonClient::new(), None)),
            #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
            profiles: ferryx_hub::chat::router::ProfileRouter::new(Vec::new()),
            #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
            meta_session_id: "meta".into(),
            effects: effects.clone(),
        };
        (launch, control)
    }

    /// A hub generation polls Telegram with one connector only when a token and the owner are
    /// set; its end stops that poller before the next generation starts the next one. The Bot
    /// API stand-in holds every `getUpdates` open, so each live poller has exactly one call in
    /// flight and a second poller would show as a second call.
    #[cfg(feature = "hub-telegram")]
    #[tokio::test]
    async fn one_telegram_poller_runs_per_generation_and_none_without_a_token() {
        const TOKEN: &str = "123456:stub-token";
        let (polls, mut polled) = tokio::sync::mpsc::unbounded_channel::<String>();
        let app = axum::Router::new().route(
            "/{bot}/{method}",
            axum::routing::post(
                move |axum::extract::Path((bot, method)): axum::extract::Path<(String, String)>| {
                    let polls = polls.clone();
                    async move {
                        if method == "getUpdates" {
                            let _ = polls.send(bot);
                            std::future::pending::<()>().await;
                        }
                        axum::Json(json!({ "ok": true, "result": true }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // A file database, opened as the hub opens it. Ending a generation drops its queries in
        // flight, and the pool may replace the connection they ran on; an in-memory database
        // lives only in that one connection, so its replacement would be empty and the next
        // generation's poll would fail on missing tables instead of polling.
        let dir = tempfile::tempdir().unwrap();
        let pool = ferryx_hub::storage::connect(&dir.path().join("hub.db")).await.unwrap();
        let (launch, _) = test_launch(pool, HubConfig::default(), &CountingEffects::new());
        let no_token = TelegramSetup { token: false, owner: Some("4242".into()) };
        assert!(telegram_connector(&launch, &no_token).is_none(), "no token, no poller");
        let no_owner = TelegramSetup { token: true, owner: None };
        assert!(telegram_connector(&launch, &no_owner).is_none(), "no owner, no poller");

        let setup = TelegramSetup { token: true, owner: Some("4242".into()) };
        for generation in 1..=2 {
            let telegram = telegram_connector(&launch, &setup).expect("a token and an owner start Telegram");
            let poller = spawn_telegram_poller(ferryx_hub::chat::telegram::with_test_api(
                base.clone(),
                TOKEN.to_owned(),
                telegram.serve(),
            ));
            let running = Generation { tasks: vec![poller], mhc_supervisor: None, supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(), installed: Default::default() };
            let bot = tokio::time::timeout(std::time::Duration::from_secs(30), polled.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "generation {generation} never polled: {:?}",
                        ferryx_hub::chat::telegram::connector_status()
                    )
                })
                .expect("the stand-in is serving");
            assert_eq!(bot, format!("bot{TOKEN}"));
            assert!(polled.try_recv().is_err(), "generation {generation} polls with more than one poller");
            assert!(ferryx_hub::chat::telegram::connector_status().running);
            running.end().await;
            assert!(
                !ferryx_hub::chat::telegram::connector_status().running,
                "generation {generation}'s end left its poller running"
            );
        }
        assert!(polled.try_recv().is_err(), "a poller outlived its generation");
    }

    /// A config that arms the supervisor pane, so a start that got past the gate would launch it.
    fn pane_config() -> HubConfig {
        HubConfig {
            supervisor_pane: true,
            supervisor_cwd: Some(std::env::temp_dir()),
            ..HubConfig::default()
        }
    }

    /// Boot (what `start` runs once the hub is open) on a standby: no stored reply is posted,
    /// no pane is launched, no generation runs, nothing is sent; the hub is still published.
    #[tokio::test]
    async fn a_standby_boot_flushes_nothing_launches_no_pane_and_runs_no_generation() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::clear_stopped(&pool).await.unwrap();
        let effects = CountingEffects::new();
        let (launch, control) = test_launch(pool, pane_config(), &effects);
        let lease = FakeLease::new(false, false);

        let running = boot_hub(&launch, false, Some(&lease as &dyn LeaseGate)).await;

        assert!(running.lock().await.is_none(), "a standby boots without a generation");
        assert_eq!(effects.counts(), (0, 0, 0), "no flush, no pane, no generation");
        assert!(control.ops().is_empty(), "nothing was sent");
        let (_, published) = supervisor_view().expect("the hub is published for the view");
        assert!(Arc::ptr_eq(&published, &running));

        // The same boot on the holder (pane off, so no launcher is installed) runs the effects.
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let (launch, _) = test_launch(pool, HubConfig::default(), &effects);
        let holder = FakeLease::new(true, false);
        let running = boot_hub(&launch, false, Some(&holder as &dyn LeaseGate)).await;
        assert!(running.lock().await.is_some());
        assert_eq!(effects.counts(), (1, 0, 1));
    }

    /// [`start_opened`] with a relay whose lease client answers `holder`: the gate it bound and
    /// the running slot control.sock was served with.
    async fn start_opened_with(launch: HubLaunch, holder: bool) -> (Arc<dyn LeaseGate>, SupervisorView) {
        set_lease_gate(None);
        let (_published, published) = tokio::sync::watch::channel(0u64);
        let bound = Arc::new(std::sync::Mutex::new(Vec::<Arc<dyn LeaseGate>>::new()));
        let served = Arc::new(std::sync::Mutex::new(None::<Arc<tokio::sync::Mutex<Option<Generation>>>>));
        let binds = Arc::clone(&bound);
        let serves = Arc::clone(&served);
        let followers = start_opened(
            launch,
            false,
            published,
            move || Some(holder),
            move |holder: bool, _wanted: tokio::sync::watch::Sender<bool>, _carried| {
                let gate: Arc<dyn LeaseGate> = Arc::new(FakeLease::new(holder, false));
                binds.lock().unwrap().push(Arc::clone(&gate));
                let (generation, _ended) = pending_generation();
                let task = generation.tasks.into_iter().next().unwrap();
                async move { (gate, task) }
            },
            None,
            move |running, _launch| *serves.lock().unwrap() = Some(running),
        )
        .await;
        for task in followers {
            task.abort();
        }
        let gate = bound.lock().unwrap().pop().expect("the relay's lease client was bound");
        let running = served.lock().unwrap().take().expect("control.sock was served");
        let (hub, published) = supervisor_view().expect("the hub is published for the view");
        assert!(Arc::ptr_eq(&published, &running), "control.sock serves the published slot");
        (gate, (hub, running))
    }

    /// `start` once the hub is open, on a standby: the lease client bound to the relay is the
    /// installed gate and the one the boot asks, so no stored reply is posted, no pane is
    /// launched, no generation runs and nothing is sent; control.sock serves the published slot.
    #[tokio::test]
    async fn a_standby_start_flushes_nothing_launches_no_pane_and_runs_no_generation() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::clear_stopped(&pool).await.unwrap();
        let effects = CountingEffects::new();
        let (launch, control) = test_launch(pool, pane_config(), &effects);

        let (gate, (_, running)) = start_opened_with(launch, false).await;

        assert!(lease_gate().is_some_and(|installed| Arc::ptr_eq(&installed, &gate)), "the bound gate is installed");
        assert!(running.lock().await.is_none(), "a standby starts without a generation");
        assert_eq!(effects.counts(), (0, 0, 0), "no flush, no pane, no generation");
        assert!(control.ops().is_empty(), "nothing was sent");
        set_lease_gate(None);
    }

    #[tokio::test]
    async fn a_published_standby_refuses_lifecycle_writes_with_the_service_failure() {
        let pool = ferryx_hub::storage::memory().await.expect("hub database");
        let effects = CountingEffects::new();
        let (launch, _) = test_launch(pool.clone(), HubConfig::default(), &effects);
        let running = Arc::new(tokio::sync::Mutex::new(None));
        publish_hub(&launch, &running);
        stand_by_for_test(Some(("mach-b", "Laptop B")));
        let expected = standby_refusal().expect("standby failure").to_json();
        let refused = lane_lifecycle("apply", json!({
            "worktreeKey": "p:ferryx/code/ferryx", "workspaceId": "ferryx",
            "path": "/code/ferryx", "action": "pin", "pinned": true,
        })).await;
        stand_by_for_test(None);
        slot_set(&SUPERVISOR_VIEW, None);
        slot_set(&SUPERVISOR_LAUNCH, None);
        assert_eq!(refused.expect_err("standby must refuse").to_json(), expected);
        let model = ferryx_hub::lanes::lifecycle::model(&pool, "2026-11-15T00:00:00Z")
            .await.expect("read lifecycle rows");
        assert!(model.sections.is_empty(), "the published stale database was not written");
    }

    #[tokio::test]
    async fn a_standby_forwards_lane_lifecycle_to_the_paired_holder_and_preserves_domain_status() {
        struct LifecycleForwardHosts {
            host: crate::paired_host::inventory::HostView,
            reply: parking_lot::Mutex<Value>,
            seen: parking_lot::Mutex<Vec<(String, Value)>>,
        }
        #[async_trait]
        impl holder_link::PairedHosts for LifecycleForwardHosts {
            async fn list(&self) -> Result<Vec<crate::paired_host::inventory::HostView>, String> {
                Ok(vec![self.host.clone()])
            }
            async fn redeem(
                &self,
                _request: crate::paired_host::service::RedeemGrantRequest,
            ) -> Result<crate::paired_host::inventory::HostView, String> {
                Ok(self.host.clone())
            }
            async fn send(
                &self,
                _host: &crate::paired_host::inventory::HostView,
                operation: crate::paired_host::client::Operation,
            ) -> Result<Value, crate::paired_host::client::ClientError> {
                match operation {
                    crate::paired_host::client::Operation::LaneLifecycle { operation, body } => {
                        self.seen.lock().push((operation, body));
                        Ok(self.reply.lock().clone())
                    }
                    _ => Err(crate::paired_host::client::ClientError::local("UNEXPECTED_OP")),
                }
            }
        }
        struct UnusedAccount;
        #[async_trait]
        impl holder_link::AccountGrants for UnusedAccount {
            async fn grant_on(
                &self,
                _holder_machine_id: &str,
            ) -> Result<crate::paired_host::service::RedeemGrantRequest, String> {
                Err("should not redeem when already paired".into())
            }
        }

        let link = holder_link::HolderLink::new();
        let holder = holder_link::Holder {
            machine_id: Some("mach-b".into()),
            label: Some("Laptop B".into()),
        };
        let hosts = LifecycleForwardHosts {
            host: paired_host("mach-b"),
            reply: parking_lot::Mutex::new(json!({
                "status": 200,
                "value": { "sections": [], "revision": 3 },
            })),
            seen: parking_lot::Mutex::new(Vec::new()),
        };
        let (status, value) = forward_lane_lifecycle_with(
            &link,
            &holder,
            &hosts,
            &UnusedAccount,
            "identities",
            json!([{ "worktreeKey": "p:ferryx/code/ferryx", "workspaceId": "ferryx", "path": "/code/ferryx" }]),
        )
        .await
        .expect("forwarded read succeeds");
        assert_eq!(status, 200);
        assert_eq!(value, json!({ "sections": [], "revision": 3 }));

        *hosts.reply.lock() = json!({
            "status": 409,
            "value": { "stale": true, "error": "the row moved on" },
        });
        let (status, conflict) = forward_lane_lifecycle_with(
            &link,
            &holder,
            &hosts,
            &UnusedAccount,
            "apply",
            json!({ "worktreeKey": "p:ferryx/code/ferryx", "action": "pin", "pinned": true }),
        )
        .await
        .expect("domain conflict envelope preserved");
        assert_eq!(status, 409);
        assert_eq!(conflict["stale"], true);
        assert_eq!(hosts.seen.lock().len(), 2);
        assert_eq!(hosts.seen.lock()[0].0, "identities");
        assert_eq!(hosts.seen.lock()[1].0, "apply");
    }

    /// control.sock `report` on a standby is refused with SUPERVISOR_STANDBY naming the holder
    /// and stores nothing: the same report on a serving daemon is then queued as new, not
    /// answered as a duplicate.
    #[tokio::test]
    async fn a_standby_refuses_a_control_report_and_stores_nothing() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let effects = CountingEffects::new();
        let (launch, _) = test_launch(pool, HubConfig::default(), &effects);
        let line = json!({"op":"report", "source":"autopilot", "topic":"card:42",
            "salience":"action", "body":"check the new posting", "state":"eligible"});
        let op = ferryx_hub::control::parse_control(&line.to_string()).unwrap();

        // The English body must not depend on the owner language configured on this host.
        let english = ferryx_hub::locale::OwnerLocale::english_utc();
        stand_by_for_test(Some(("mach-b", "Laptop B")));
        let refused = ferryx_hub::locale::scope(english.clone(), report_control_reply(&launch, &op))
            .await
            .unwrap();
        stand_by_for_test(None);

        assert_eq!(refused["status"], "standby", "{refused}");
        assert_eq!(refused["op"], "report");
        assert_eq!(refused["code"], ferryx_hub::holder::SUPERVISOR_STANDBY);
        assert_eq!(refused["holder"], "Laptop B");
        assert!(refused["outbox_id"].is_null(), "{refused}");

        let served = ferryx_hub::locale::scope(english, report_control_reply(&launch, &op))
            .await
            .unwrap();
        assert_eq!(served["status"], "ok", "{served}");
        assert_eq!(served["decision"], "sent", "the standby stored nothing to dedupe against: {served}");
        assert!(served["outbox_id"].as_i64().is_some(), "{served}");
    }

    /// One idle reading ends exactly one supervisor run, which the supervisor's completion path
    /// grades once: there is no second, legacy grading of the same turn. The pane's legacy turn
    /// (if one still runs there) is only cleared, and only after a working reading; an idle
    /// reading that repeats clears nothing more.
    #[test]
    fn one_idle_reading_settles_one_run_and_grades_nothing_else() {
        use crate::agent_control::events::AgentObservation;
        use crate::agent_control::{AgentStateSource, AgentTier};
        let reading = |state: AgentControlState, sequence: u64| AgentObservation {
            sequence,
            session_id: "pane-1".into(),
            state,
            state_source: AgentStateSource::Provider,
            tier: AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            state_since_ms: None,
            screen_changed_at_ms: None,
            read: false,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        };
        let mut worked = std::collections::HashSet::new();
        let none = Settles { pty_run: false, legacy_turn: false };
        assert_eq!(settles_of(&mut worked, &reading(AgentControlState::Working, 1)), none);
        assert_eq!(
            settles_of(&mut worked, &reading(AgentControlState::Idle, 2)),
            Settles { pty_run: true, legacy_turn: true }
        );
        // The same idle state read again: the run's settle is an idempotent no-op in the store,
        // and no legacy turn is cleared twice.
        assert_eq!(
            settles_of(&mut worked, &reading(AgentControlState::Idle, 3)),
            Settles { pty_run: true, legacy_turn: false }
        );
        // An idle reading with a pending prompt is a question, not the end of a turn.
        let mut asking = reading(AgentControlState::Working, 4);
        settles_of(&mut worked, &asking);
        asking.state = AgentControlState::Idle;
        asking.prompt_id = Some("p1".into());
        assert_eq!(settles_of(&mut worked, &asking), none);
    }

    /// A legacy turn that ended while no generation listened (its pane is already idle at start)
    /// is settled by the generation's startup sweep, so the conversion that waits for it ends at
    /// once instead of at its 10-minute drain; a pane already working is remembered, so its idle
    /// reading in the loop ends its turn too. After the conversion nothing is cleared any more.
    #[tokio::test]
    async fn the_startup_sweep_settles_a_legacy_turn_that_ended_before_the_generation() {
        use crate::agent_control::events::AgentObservation;
        use crate::agent_control::{AgentStateSource, AgentTier};
        use ferryx_hub::goals::contract::{contract_of, set_contract, set_proposal, RequirementSpec};
        use ferryx_hub::goals::{GoalMode, ProposalState};
        let reading = |session: &str, state: AgentControlState| AgentObservation {
            sequence: 1,
            session_id: session.into(),
            state,
            state_source: AgentStateSource::Provider,
            tier: AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            state_since_ms: None,
            screen_changed_at_ms: None,
            read: false,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        };
        let pool = ferryx_hub::storage::memory().await.unwrap();
        for (lane, pane) in [("ledger", "pane-done"), ("nightly", "pane-busy")] {
            ferryx_hub::lanes::state::insert_lane(&pool, lane, "Legacy", "lead", "/repo", "file marker")
                .await
                .unwrap();
            let requirement = RequirementSpec { id: "r1".into(), text: "runs".into(), verifier: "true".into() };
            set_contract(&pool, lane, &[requirement], GoalMode::Full, 5).await.unwrap();
            ferryx_hub::lanes::state::set_pane(&pool, lane, pane).await.unwrap();
            set_proposal(&pool, lane, "run the tests", &[], ProposalState::Sent, None).await.unwrap();
        }
        let (done, converted) = tokio::sync::watch::channel(false);
        let mut worked = std::collections::HashSet::new();
        let mut runs = Vec::new();
        sweep_latest(
            &pool,
            &mut worked,
            &converted,
            [reading("pane-done", AgentControlState::Idle), reading("pane-busy", AgentControlState::Working)],
            |latest| runs.push(latest.session_id.clone()),
        )
        .await;
        assert_eq!(runs, ["pane-done"], "the idle pane's run settles");
        assert!(worked.contains("pane-busy"), "the working pane is remembered");
        assert!(contract_of(&pool, "ledger").await.unwrap().unwrap().proposal.is_none(), "the ended turn is cleared");

        // The working pane's idle reading in the loop ends its turn; the conversion that waited
        // for it then finishes long before its drain, with nothing expired.
        let conversion = tokio::spawn({
            let pool = pool.clone();
            async move { ferryx_hub::supervisor::cutover::convert_at_startup(&pool, LEGACY_TURN_DRAIN).await }
        });
        let idle = reading("pane-busy", AgentControlState::Idle);
        assert_eq!(settles_of(&mut worked, &idle), Settles { pty_run: true, legacy_turn: true });
        assert!(ferryx_hub::supervisor::cutover::settle_legacy_turn(&pool, "pane-busy").await.unwrap());
        let finished = tokio::time::timeout(std::time::Duration::from_secs(10), conversion)
            .await
            .expect("the conversion ends with the settle, not the drain")
            .unwrap()
            .unwrap();
        assert!(finished.expired.is_empty(), "{finished:?}");

        // After the conversion the sweep clears nothing.
        done.send_replace(true);
        set_proposal(&pool, "ledger", "left over", &[], ProposalState::Sent, None).await.unwrap();
        sweep_latest(&pool, &mut worked, &converted, [reading("pane-done", AgentControlState::Idle)], |_| {}).await;
        assert!(contract_of(&pool, "ledger").await.unwrap().unwrap().proposal.is_some(), "no write after the conversion");
    }

    /// approve_rerun is holder-only on control.sock; the status read and a serving daemon are
    /// not refused.
    #[test]
    fn a_standby_refuses_control_approve_rerun() {
        use ferryx_hub::control::ControlOp;
        stand_by_for_test(Some(("mach-b", "Laptop B")));
        let refused = standby_control_refusal(&ControlOp::ApproveRerun(7))
            .expect("a standby refuses a holder-only op");
        let status = standby_control_refusal(&ControlOp::Status);
        stand_by_for_test(None);

        assert_eq!(refused["op"], "approve_rerun");
        assert_eq!(refused["code"], ferryx_hub::holder::SUPERVISOR_STANDBY);
        assert_eq!(refused["holder"], "Laptop B");
        assert!(status.is_none(), "status is a read and stays served");
        assert!(
            standby_control_refusal(&ControlOp::ApproveRerun(7)).is_none(),
            "a serving daemon runs approve_rerun"
        );
    }

    /// A chat transport that counts what reached it.
    #[derive(Default)]
    struct CountingChat(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl ferryx_hub::chat::router::Outbound for CountingChat {
        async fn send(&self, _session: &ferryx_hub::chat::session::SessionKey, _text: &str) -> ferryx_hub::error::Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    /// Effects whose flush is the daemon's real one ([`DaemonEffects`]), counted.
    #[derive(Default)]
    struct FlushingEffects(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl GenerationEffects for FlushingEffects {
        async fn flush_pending(&self, pool: &ferryx_hub::goals::SqlitePool) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            DaemonEffects.flush_pending(pool).await;
        }

        async fn launch_pane(&self, _launch: &HubLaunch, _cwd: &str, _command: &[String]) {}

        async fn spawn(&self, _launch: &HubLaunch) -> Generation {
            Generation {
                tasks: Vec::new(),
                mhc_supervisor: None,
                supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
                installed: Default::default(),
            }
        }
    }

    /// A standby lease for the thread that created it only. The holder gate it backs is
    /// process-wide, so tests running beside this one on other threads still see a holder.
    struct StandbyOnThisThread(std::thread::ThreadId);

    #[async_trait]
    impl LeaseGate for StandbyOnThisThread {
        fn allows_hub(&self) -> bool {
            std::thread::current().id() != self.0
        }

        fn current_role(&self) -> Role {
            if self.allows_hub() { Role::Holder { fence: 7 } } else { held_by_b() }
        }

        async fn try_acquire(&self) -> Option<Role> {
            Some(self.current_role())
        }
    }

    /// A standby start with the holder gate installed the way `spawn_lease_client` binds it:
    /// a stored chat reply is neither flushed by the boot nor delivered by a flush under the
    /// installed gate; it stays queued for the holder.
    #[tokio::test]
    async fn a_standby_start_leaves_a_stored_chat_reply_undelivered() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::clear_stopped(&pool).await.unwrap();
        let session = ferryx_hub::chat::session::SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1");
        let standby: ferryx_hub::holder::HolderGate = Arc::new(|| false);
        ferryx_hub::holder::scope(standby, ferryx_hub::chat::reply::chat_reply(&pool, &session, "queued", None))
            .await
            .unwrap();
        assert_eq!(ferryx_hub::chat::reply::pending(&pool).await.unwrap().len(), 1, "seeded");
        let counting = CountingEffects::new();
        let (mut launch, control) = test_launch(pool.clone(), pane_config(), &counting);
        let effects = Arc::new(FlushingEffects::default());
        launch.effects = effects.clone();
        let transport = Arc::new(CountingChat::default());
        set_lease_gate(None);
        let (_published, published) = tokio::sync::watch::channel(0u64);

        let work = async {
            let followers = start_opened(
                launch,
                false,
                published,
                move || Some(()),
                move |(), _wanted: tokio::sync::watch::Sender<bool>, _carried| {
                    let gate: Arc<dyn LeaseGate> = Arc::new(StandbyOnThisThread(std::thread::current().id()));
                    // As `spawn_lease_client`: the bound client is the hub crate's holder gate.
                    install_holder_gate(Some(Arc::clone(&gate)));
                    let (generation, _ended) = pending_generation();
                    let task = generation.tasks.into_iter().next().unwrap();
                    async move { (gate, task) }
                },
                None,
                |_running, _launch| {},
            )
            .await;
            for task in followers {
                task.abort();
            }
            // Even a flush that ran now would ask the installed gate and post nothing.
            DaemonEffects.flush_pending(&pool).await;
        };
        ferryx_hub::chat::reply::with_transport(transport.clone(), work).await;

        assert_eq!(effects.0.load(std::sync::atomic::Ordering::SeqCst), 0, "the standby boot flushed nothing");
        assert_eq!(transport.0.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing reached the chat transport");
        assert_eq!(ferryx_hub::chat::reply::pending(&pool).await.unwrap().len(), 1, "the reply stays queued");
        assert!(control.ops().is_empty(), "nothing was sent");
        install_holder_gate(None);
        set_lease_gate(None);
    }

    /// The same start on the lease holder runs the boot generation through the effects.
    #[tokio::test]
    async fn a_holder_start_runs_the_generation() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::clear_stopped(&pool).await.unwrap();
        let effects = CountingEffects::new();
        let (launch, _) = test_launch(pool, HubConfig::default(), &effects);

        let (gate, (_, running)) = start_opened_with(launch, true).await;

        assert!(lease_gate().is_some_and(|installed| Arc::ptr_eq(&installed, &gate) && installed.allows_hub()));
        assert!(running.lock().await.is_some(), "the holder starts a generation");
        assert_eq!(effects.counts(), (1, 0, 1));
        set_lease_gate(None);
    }

    /// The control.sock / CLI / phone start path asks the installed lease, not a test-only one.
    #[tokio::test]
    async fn the_control_socket_start_is_refused_on_standby() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::mark_stopped(&pool).await.unwrap();
        let effects = CountingEffects::new();
        let (launch, control) = test_launch(pool.clone(), HubConfig::default(), &effects);
        let lease = Arc::new(FakeLease::new(false, false));
        set_lease_gate(Some(lease.clone() as Arc<dyn LeaseGate>));
        let running = tokio::sync::Mutex::new(None);

        let refused = start_generation(&running, &launch).await.unwrap_err();

        assert!(
            matches!(&refused, HubStartError::Standby { holder_label, .. } if holder_label.as_deref() == Some("Laptop B")),
            "{refused:?}"
        );
        assert_eq!(lease.acquires.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(effects.counts(), (0, 0, 0));
        assert!(control.ops().is_empty());
        assert!(running.lock().await.is_none());
        assert!(ferryx_hub::control::is_stopped(&pool).await.unwrap(), "a refused start writes nothing");
        set_lease_gate(None);
    }

    /// Lease loss on the published hub: the generation the view shows is aborted and the pool
    /// the view and the next generation use keeps hub_stopped=0; regaining runs one again.
    #[tokio::test]
    async fn a_stand_down_leaves_the_published_hub_unstopped_and_regaining_starts_it() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let config = HubConfig { database_path: Some(dir.path().join("hub.sqlite")), ..HubConfig::default() };
        let effects = CountingEffects::new();
        let (launch, _) = test_launch(pool, config, &effects);
        let (generation, ended) = pending_generation();
        publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(Some(generation))));
        let (hub, running) = supervisor_view().unwrap();
        ferryx_hub::control::clear_stopped(&hub.pool).await.unwrap();
        let (wanted, decisions) = tokio::sync::watch::channel(true);
        let follower = tokio::spawn(follow_lease(decisions, Arc::clone(&running), promote_generation));
        let limit = std::time::Duration::from_secs(10);

        wanted.send_replace(false);
        assert!(tokio::time::timeout(limit, ended).await.expect("bounded").is_err(), "the task was aborted");
        assert!(running.lock().await.is_none());
        let (hub, _) = supervisor_view().unwrap();
        assert!(!ferryx_hub::control::is_stopped(&hub.pool).await.unwrap(), "the view's pool is not stopped");
        let launch = supervisor_launch().unwrap();
        assert!(!ferryx_hub::control::is_stopped(&launch.hub.pool).await.unwrap(), "the next generation's pool is not stopped");
        assert_eq!(effects.counts(), (0, 0, 0));

        let mut spawned = effects.spawned.subscribe();
        wanted.send_replace(true);
        tokio::time::timeout(limit, spawned.wait_for(|spawned| *spawned == 1))
            .await
            .expect("bounded")
            .expect("spawned");
        assert!(running.lock().await.is_some(), "regaining the lease runs a generation again");
        follower.abort();
    }

    /// After a promotion reopens the hub on a staged database, the supervisor's autonomy, its
    /// undo and its standing rules act on the reopened hub, not the closed standby pool: the
    /// pause flag reads as set by the owner (not "unreadable, so paused"), the rules list, and
    /// an autonomous answer's undo reaches autonomy over the new hub's log.
    #[tokio::test]
    async fn after_a_promotion_autonomy_undo_and_rules_act_on_the_reopened_hub() {
        use ferryx_hub::supervisor::activity::SqliteActionLog;
        use ferryx_hub::supervisor::panel_contract::{ActionEntry, ActionKind, ActionLog, SessionRef, UndoHandle};
        use ferryx_hub::supervisor::undo::UndoError;
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("hub.sqlite");
        let local = ferryx_hub::storage::connect(&database).await.unwrap();
        let imported = ferryx_hub::storage::connect(&staged_database(&database).unwrap()).await.unwrap();
        // Stopped, so the promotion reopens the hub and runs no generation.
        ferryx_hub::control::mark_stopped(&imported).await.unwrap();
        ferryx_hub::storage::close_fully(&imported).await;
        let config = HubConfig { database_path: Some(database.clone()), ..HubConfig::default() };
        let effects = CountingEffects::new();
        let (launch, _) = test_launch(local.clone(), config, &effects);
        let state = Arc::clone(launch.server.remote_state());
        panel_autonomy::install(&launch).await;
        publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));

        assert!(promote_generation().await.is_none(), "the imported hub is stopped");

        assert!(local.is_closed(), "the standby's pool was closed for the swap");
        let (hub, _) = supervisor_view().unwrap();
        assert!(!hub.pool.is_closed());
        let autonomy = panel_autonomy::installed().expect("autonomy over the reopened hub");
        assert!(!autonomy.gate().paused().await, "the pause flag is read from an open hub");
        assert!(panel_autonomy::recovery().is_some());
        let rules = rule_store(&state).expect("the reopened hub's rules");
        assert_eq!(rules.list().await.unwrap().len(), 4, "the default rules of the reopened hub");
        let stored = SqliteActionLog::new(hub.pool.clone())
            .upsert_incident(ActionEntry {
                id: 0,
                incident_key: "answer-1".into(),
                session_ref: Some(SessionRef::new("local", "s-1")),
                kind: ActionKind::Answered,
                summary: "Answered npm".into(),
                basis: "you chose npm before".into(),
                evidence: Vec::new(),
                undo: Some(UndoHandle {
                    kind: ferryx_hub::supervisor::autonomy::RESTORE_DECISION.into(),
                    payload: json!({ "sessionRef": "local:s-1", "promptId": "p1", "screenRevision": "rev-1", "optionIndex": 0 }),
                }),
                live: false,
                created_at_ms: 10,
                updated_at_ms: 10,
            })
            .await
            .unwrap();
        // Autonomy over the reopened hub finds the entry; no answer of its own is on record, so
        // the screen moved on (STALE), not a storage failure on a closed pool.
        match undo_supervisor_action(&state, stored.id).await {
            Err(SupervisorControlError::Undo(UndoError::Stale(id))) => assert_eq!(id, stored.id),
            other => panic!("undo after a promotion answered {other:?}"),
        }
        hub.pool.close().await;
    }

    /// Promotion with a staged database: the hub reopens on it before the first generation,
    /// which sees a goal that exists only in the imported database.
    #[tokio::test]
    async fn a_promotion_reopens_the_hub_on_the_staged_database_before_the_first_generation() {
        use ferryx_hub::goals::contract::RequirementSpec;
        use ferryx_hub::goals::GoalMode;
        use ferryx_hub::supervisor::{self as sv, AdmitRequest, ChannelProvider, ExecutionKind, ExecutionTarget};
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("hub.sqlite");
        let local = ferryx_hub::storage::connect(&database).await.unwrap();
        let imported = ferryx_hub::storage::connect(&staged_database(&database).unwrap()).await.unwrap();
        let owner = "slack:T1:U-owner";
        let (identity, project, _) =
            sv::provision_owner(&imported, owner, "ferryx", "github.com/example/ferryx", "host-b", "/repo/.git")
                .await
                .unwrap();
        let request = AdmitRequest {
            supervisor_id: identity.supervisor_id,
            owner_principal: owner.into(),
            source_adapter: ChannelProvider::Desktop,
            source_message_id: "d-1".into(),
            body: "Create result.txt containing READY.".into(),
            project_id: project.project_id,
            channel_binding_id: None,
            target: ExecutionTarget { kind: ExecutionKind::Pty, host_id: "host-b".into() },
            title: "Write result.txt".into(),
            cwd: "/repo".into(),
            instruction: "Create result.txt containing READY.".into(),
            requirements: vec![RequirementSpec {
                id: "r1".into(),
                text: "result.txt contains READY".into(),
                verifier: "test -f result.txt".into(),
            }],
            mode: GoalMode::Full,
            turn_limit: 5,
            operation_grant: sv::admission::OperationClass::BASELINE.to_vec(),
        };
        let goal_id = sv::admit_request(&imported, &ferryx_hub::supervisor::SupervisorRuntime::new(), &request).await.unwrap().receipt.goal_id;
        ferryx_hub::control::clear_stopped(&imported).await.unwrap();
        ferryx_hub::storage::close_fully(&imported).await;
        assert!(sv::goal_of(&local, &goal_id).await.unwrap().is_none(), "the goal is only in the import");
        let config = HubConfig { database_path: Some(database.clone()), ..HubConfig::default() };
        let effects = CountingEffects::new();
        let (launch, _) = test_launch(local.clone(), config, &effects);
        let running = Arc::new(tokio::sync::Mutex::new(None));
        publish_hub(&launch, &running);

        let generation = promote_generation().await;

        assert!(generation.is_some(), "the imported hub is not stopped, so a generation runs");
        assert!(local.is_closed(), "the standby's pool was closed for the swap");
        let first = effects.pools.lock().unwrap().first().cloned().expect("one generation");
        assert!(sv::goal_of(&first, &goal_id).await.unwrap().is_some(), "the first generation sees the imported goal");
        let (hub, view_running) = supervisor_view().unwrap();
        assert!(Arc::ptr_eq(&view_running, &running), "the running slot is kept");
        assert!(sv::goal_of(&hub.pool, &goal_id).await.unwrap().is_some(), "the view shows the imported hub");
        assert!(std::fs::read_dir(dir.path())
            .unwrap()
            .any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with("hub.sqlite.pre-move-")));
        hub.pool.close().await;
    }

    /// A relay published after the hub started binds the lease client (a standby stands the
    /// generation down); a replaced relay rebinds it and the previous client ends. Runs on the
    /// current-thread test runtime: `follow_relay` finishes each bind before the test resumes.
    #[tokio::test]
    async fn a_relay_published_later_binds_and_a_replaced_relay_rebinds_the_lease_client() {
        set_lease_gate(None);
        let (published_tx, published) = tokio::sync::watch::channel(0u64);
        let relay = Arc::new(std::sync::Mutex::new(None::<bool>));
        let (bound_tx, mut bound) = tokio::sync::mpsc::unbounded_channel::<bool>();
        let (ended_tx, mut ended) = tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Receiver<()>>();
        let (wanted, mut decisions) = tokio::sync::watch::channel(true);
        let current = Arc::clone(&relay);
        let follower = tokio::spawn(follow_relay(
            published,
            move || *current.lock().unwrap(),
            move |holder: bool, _carried| {
                let (task, alive) = {
                    let (generation, alive) = pending_generation();
                    (generation.tasks.into_iter().next().unwrap(), alive)
                };
                let _ = ended_tx.send(alive);
                let _ = bound_tx.send(holder);
                let gate: Arc<dyn LeaseGate> = Arc::new(FakeLease::new(holder, false));
                async move { (gate, task) }
            },
            None,
            wanted,
        ));
        let limit = std::time::Duration::from_secs(10);
        assert!(lease_gate().is_none(), "account-less, no relay yet: unleased");

        *relay.lock().unwrap() = Some(false);
        published_tx.send_modify(|n| *n += 1);
        assert!(!tokio::time::timeout(limit, bound.recv()).await.expect("bounded").unwrap());
        tokio::time::timeout(limit, decisions.changed()).await.expect("bounded").unwrap();
        assert!(!*decisions.borrow_and_update(), "bound on standby: the generation stands down");
        assert!(lease_gate().is_some_and(|gate| !gate.allows_hub()), "the hub is leased now");
        let first = ended.recv().await.unwrap();

        *relay.lock().unwrap() = Some(true);
        published_tx.send_modify(|n| *n += 1);
        assert!(tokio::time::timeout(limit, bound.recv()).await.expect("bounded").unwrap());
        assert!(tokio::time::timeout(limit, first).await.expect("bounded").is_err(), "the previous client ended");
        assert!(lease_gate().is_some_and(|gate| gate.allows_hub()), "rebound to the new relay");
        follower.abort();
        set_lease_gate(None);
    }

    /// A persisted lease snapshot with the capability latched.
    fn latched_lease(
        last_role: crate::daemon::supervisor_lease_role::LastRole,
        machines: u32,
    ) -> crate::daemon::supervisor_lease_role::PersistedLease {
        crate::daemon::supervisor_lease_role::PersistedLease {
            last_role,
            last_fence: 5,
            account_machine_count: Some(machines),
            holder_machine_id: None,
            lease_capable: true,
        }
    }

    /// An enrolled, capability-latched standby boots before its relay client is published: no
    /// generation opens (no flush, no pane, no Slack), not after the boot wait either, and a
    /// relay published after start whose client binds on standby keeps it that way.
    #[tokio::test]
    async fn a_latched_standby_never_opens_a_generation_before_or_after_its_relay_is_published() {
        use crate::daemon::supervisor_lease_role::LastRole;
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::clear_stopped(&pool).await.unwrap();
        let effects = CountingEffects::new();
        let (launch, control) = test_launch(pool, pane_config(), &effects);
        set_lease_gate(None);
        // No database work happens past this point on a standby, so paused time is safe.
        tokio::time::pause();
        let (published_tx, published) = tokio::sync::watch::channel(0u64);
        let relay = Arc::new(std::sync::Mutex::new(None::<bool>));
        let current = Arc::clone(&relay);
        let (bound_tx, mut bound) = tokio::sync::mpsc::unbounded_channel::<bool>();
        let served = Arc::new(std::sync::Mutex::new(None::<Arc<tokio::sync::Mutex<Option<Generation>>>>));
        let serves = Arc::clone(&served);
        let pending = Arc::new(PendingLease::new(&latched_lease(LastRole::Standby, 2), Box::new(|| false)));

        let followers = start_opened(
            launch,
            false,
            published,
            move || *current.lock().unwrap(),
            move |holder: bool, _wanted: tokio::sync::watch::Sender<bool>, _carried| {
                let _ = bound_tx.send(holder);
                let gate: Arc<dyn LeaseGate> = Arc::new(FakeLease::new(holder, false));
                let (generation, _ended) = pending_generation();
                let task = generation.tasks.into_iter().next().unwrap();
                async move { (gate, task) }
            },
            Some(pending),
            move |running, _launch| *serves.lock().unwrap() = Some(running),
        )
        .await;
        let running = served.lock().unwrap().take().expect("control.sock was served");

        assert!(lease_gate().is_some_and(|gate| !gate.allows_hub()), "standby, not unleased");
        assert!(running.lock().await.is_none());
        tokio::time::sleep(crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER * 2).await;
        assert!(running.lock().await.is_none(), "the boot wait keeps a multi-machine standby off");

        *relay.lock().unwrap() = Some(false);
        published_tx.send_modify(|n| *n += 1);
        let limit = std::time::Duration::from_secs(10);
        assert!(!tokio::time::timeout(limit, bound.recv()).await.expect("bounded").unwrap());
        tokio::time::sleep(limit).await;

        assert!(lease_gate().is_some_and(|gate| !gate.allows_hub()), "the bound standby client is installed");
        assert!(running.lock().await.is_none(), "no generation ever opened");
        assert_eq!(effects.counts(), (0, 0, 0), "no flush, no pane, no generation");
        assert!(control.ops().is_empty(), "nothing was sent");
        for task in followers {
            task.abort();
        }
        install_holder_gate(None);
        set_lease_gate(None);
    }

    /// `start`'s boot path for an enrolled machine whose relay client is not published yet:
    /// the boot facts make it hold a pending (standby) lease, so no generation opens before a
    /// relay grants the lease. Without the pending lease it would boot unleased and run one.
    #[tokio::test]
    async fn an_enrolled_boot_without_a_relay_client_opens_no_generation_before_a_lease() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::clear_stopped(&pool).await.unwrap();
        let effects = CountingEffects::new();
        let (launch, control) = test_launch(pool, pane_config(), &effects);
        set_lease_gate(None);
        let (_published, published) = tokio::sync::watch::channel(0u64);
        let served = Arc::new(std::sync::Mutex::new(None::<Arc<tokio::sync::Mutex<Option<Generation>>>>));
        let serves = Arc::clone(&served);
        let binds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bound = Arc::clone(&binds);

        let followers = start_booted(
            launch,
            false,
            BootLeaseFacts { enrolled: true, persisted: None },
            published,
            || None::<bool>,
            move |holder: bool, _wanted: tokio::sync::watch::Sender<bool>, _carried| {
                bound.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let gate: Arc<dyn LeaseGate> = Arc::new(FakeLease::new(holder, false));
                let (generation, _ended) = pending_generation();
                let task = generation.tasks.into_iter().next().unwrap();
                async move { (gate, task) }
            },
            move |running, _launch| *serves.lock().unwrap() = Some(running),
        )
        .await;
        for task in followers {
            task.abort();
        }
        let running = served.lock().unwrap().take().expect("control.sock was served");

        assert_eq!(binds.load(std::sync::atomic::Ordering::SeqCst), 0, "no relay client to bind");
        assert!(lease_gate().is_some_and(|gate| !gate.allows_hub()), "a pending standby lease, not unleased");
        assert!(running.lock().await.is_none(), "no generation before a lease");
        assert_eq!(effects.counts(), (0, 0, 0), "no flush, no pane, no generation");
        assert!(control.ops().is_empty(), "nothing was sent");
        install_holder_gate(None);
        set_lease_gate(None);
    }

    /// An account-less install (not enrolled, no persisted lease) still boots unleased.
    #[tokio::test]
    async fn only_an_enrolled_or_latched_boot_holds_a_pending_lease() {
        let remote = Arc::clone(DaemonServer::new().remote_state());
        let facts = |enrolled, persisted| BootLeaseFacts { enrolled, persisted };
        assert!(boot_pending_lease(facts(false, None), Arc::clone(&remote)).is_none());
        assert!(boot_pending_lease(facts(true, None), Arc::clone(&remote)).is_some());
        let latched = latched_lease(crate::daemon::supervisor_lease_role::LastRole::Standby, 2);
        assert!(boot_pending_lease(facts(false, Some(latched)), remote).is_some());
    }

    /// The boot wait applies the provisional rule: only a last holder of a single-machine
    /// account starts the hub without a relay client; it starts nothing before the wait.
    #[tokio::test(start_paused = true)]
    async fn the_boot_wait_runs_the_hub_provisionally_only_for_a_last_single_machine_holder() {
        use crate::daemon::supervisor_lease_role::{LastRole, Role};
        for (persisted, provisional) in [
            (latched_lease(LastRole::Holder, 1), true),
            (latched_lease(LastRole::Holder, 2), false),
            (latched_lease(LastRole::Standby, 1), false),
            (crate::daemon::supervisor_lease_role::PersistedLease::default(), false),
        ] {
            let pending = Arc::new(PendingLease::new(&persisted, Box::new(|| false)));
            assert!(!pending.allows_hub(), "standby before the wait");
            let (wanted, decisions) = tokio::sync::watch::channel(false);
            let wait = tokio::spawn(provisional_after_boot_wait(Arc::clone(&pending), wanted));
            tokio::time::sleep(crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER - std::time::Duration::from_secs(1)).await;
            assert!(!*decisions.borrow(), "nothing starts before the boot wait");
            wait.await.unwrap();
            assert_eq!(*decisions.borrow(), provisional, "{persisted:?}");
            assert_eq!(pending.allows_hub(), provisional);
            let role = if provisional { Role::Provisional } else { Role::standby_unknown() };
            assert_eq!(pending.current_role(), role);
        }
    }

    /// An enrolled machine whose gateway mode is not Relay has no lease client: it reports
    /// standby with the RELAY_MODE_OFF reason, never an unleased holder.
    #[test]
    fn an_enrolled_machine_without_relay_mode_reports_why_the_lease_is_unavailable() {
        let off = PendingLease::new(&Default::default(), Box::new(|| true));
        let status = lease_status_with(
            Some(&off as &dyn LeaseGate),
            crate::supervisor_checkpoint::CheckpointState::default().status(0),
        );
        let wire = serde_json::to_value(&status).unwrap();
        assert_eq!(wire["role"], "standby");
        assert_eq!(wire["leaseUnavailable"]["code"], LEASE_RELAY_MODE_OFF);
        assert_eq!(wire["leaseUnavailable"]["message"], "relay mode off");

        let restoring = PendingLease::new(&Default::default(), Box::new(|| false));
        let status = lease_status_with(
            Some(&restoring as &dyn LeaseGate),
            crate::supervisor_checkpoint::CheckpointState::default().status(0),
        );
        assert!(status.lease_unavailable.is_none(), "relay mode on: the client is being restored");
        assert_eq!(status.role, ferryx_hub::control::LeaseRole::Standby);
    }

    /// A holder gate that reports a live grant.
    struct Granted(crate::daemon::supervisor_lease_client::LiveGrant);

    #[async_trait]
    impl LeaseGate for Granted {
        fn allows_hub(&self) -> bool {
            true
        }

        fn current_role(&self) -> Role {
            Role::Holder { fence: self.0.fence }
        }

        async fn try_acquire(&self) -> Option<Role> {
            Some(self.current_role())
        }

        fn live_grant(&self) -> Option<crate::daemon::supervisor_lease_client::LiveGrant> {
            Some(self.0)
        }
    }

    /// A replaced relay rebinds the lease client with the live grant of the replaced one, and
    /// the holder's generation is not stood down by the replacement.
    #[tokio::test]
    async fn a_rebind_carries_the_live_grant_and_keeps_the_holder_running() {
        set_lease_gate(None);
        let grant = crate::daemon::supervisor_lease_client::LiveGrant {
            fence: 7,
            deadline: std::time::SystemTime::now() + std::time::Duration::from_secs(60),
        };
        let (published_tx, published) = tokio::sync::watch::channel(0u64);
        let (carried_tx, mut carried) =
            tokio::sync::mpsc::unbounded_channel::<Option<crate::daemon::supervisor_lease_client::LiveGrant>>();
        let (wanted, decisions) = tokio::sync::watch::channel(true);
        let first: Arc<dyn LeaseGate> = Arc::new(Granted(grant));
        let (generation, first_alive) = pending_generation();
        let first_task = generation.tasks.into_iter().next().unwrap();
        let follower = tokio::spawn(follow_relay(
            published,
            || Some(()),
            move |(), resumed| {
                let _ = carried_tx.send(resumed);
                // As the real client: holder on the carried grant from the start.
                let gate: Arc<dyn LeaseGate> = match resumed {
                    Some(grant) => Arc::new(Granted(grant)),
                    None => Arc::new(FakeLease::new(false, false)),
                };
                let (generation, _alive) = pending_generation();
                let task = generation.tasks.into_iter().next().unwrap();
                async move { (gate, task) }
            },
            Some((first, first_task)),
            wanted,
        ));
        let limit = std::time::Duration::from_secs(10);

        published_tx.send_modify(|n| *n += 1);
        let resumed = tokio::time::timeout(limit, carried.recv()).await.expect("bounded").unwrap();

        assert_eq!(resumed, Some(grant), "the replaced client's grant was carried");
        assert!(tokio::time::timeout(limit, first_alive).await.expect("bounded").is_err(), "the previous client ended");
        assert!(lease_gate().is_some_and(|gate| gate.allows_hub() && gate.live_grant() == Some(grant)));
        assert!(*decisions.borrow(), "the holder generation was not stood down");
        follower.abort();
        set_lease_gate(None);
    }

    /// The desktop's Turn on where there is no control socket (Windows): `SupervisorHubStart`
    /// over the daemon wire starts the stopped hub in process for the owner's own process, and
    /// a second start reports it already ran. Starting clears the owner's Stop, so a connection
    /// whose process is not identified (a pane could be behind it) is refused and the hub stays
    /// stopped.
    #[tokio::test]
    async fn the_daemon_wire_hub_start_starts_the_stopped_hub_for_the_owner_only() {
        use crate::daemon::supervisor_peer::PeerOrigin;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        set_lease_gate(None);
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::mark_stopped(&pool).await.unwrap();
        let effects = CountingEffects::new();
        let (launch, _) = test_launch(pool.clone(), HubConfig::default(), &effects);
        let running = Arc::new(tokio::sync::Mutex::new(None));
        publish_hub(&launch, &running);
        let server = Arc::clone(&launch.server);
        let exchange = |origin: Option<PeerOrigin>| {
            let server = Arc::clone(&server);
            async move {
                let (client, server_side) = tokio::io::duplex(64 * 1024);
                let serving = tokio::spawn({
                    let server = Arc::clone(&server);
                    async move {
                        match origin {
                            Some(origin) => server.handle_client_with_origin(server_side, origin).await,
                            None => server.handle_client(server_side).await,
                        }
                    }
                });
                let mut frame = json!({"type": "supervisorHubStart"});
                if let Some(token) = server.transport_token() {
                    frame["token"] = json!(token);
                }
                let (read_half, mut write_half) = tokio::io::split(client);
                write_half.write_all(format!("{frame}\n").as_bytes()).await.unwrap();
                let mut line = String::new();
                tokio::io::BufReader::new(read_half).read_line(&mut line).await.unwrap();
                serving.abort();
                serde_json::from_str::<DaemonResponse>(line.trim()).unwrap()
            }
        };

        match exchange(None).await {
            DaemonResponse::Error { code, .. } => assert_eq!(code.as_deref(), Some("FORBIDDEN")),
            other => panic!("an unidentified peer's start answered {other:?}"),
        }
        assert_eq!(effects.counts().2, 0, "a refused start runs nothing");
        assert!(ferryx_hub::control::is_stopped(&pool).await.unwrap(), "the owner's stop stands");

        let owner = own_process_origin().await;
        assert!(matches!(owner, PeerOrigin::Process(_)), "{owner:?}");
        match exchange(Some(owner)).await {
            DaemonResponse::SupervisorControlOk { result } => assert_eq!(result, json!({"started": true})),
            other => panic!("the owner's first start answered {other:?}"),
        }
        assert_eq!(effects.counts().2, 1, "one generation runs");
        assert!(running.lock().await.is_some());
        assert!(!ferryx_hub::control::is_stopped(&pool).await.unwrap(), "the owner's stop is cleared");
        match exchange(Some(owner)).await {
            DaemonResponse::SupervisorControlOk { result } => assert_eq!(result, json!({"started": false})),
            other => panic!("the owner's second start answered {other:?}"),
        }
        assert_eq!(effects.counts().2, 1, "an already running hub is not started again");
    }

    /// This test process as the daemon identifies a peer: the kernel's process table on unix,
    /// the owner of a real loopback connection on Windows.
    async fn own_process_origin() -> crate::daemon::supervisor_peer::PeerOrigin {
        #[cfg(unix)]
        {
            crate::daemon::supervisor_peer::identify(Some(std::process::id()))
        }
        #[cfg(windows)]
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (client, accepted) = tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
            let _client = client.unwrap();
            let stream = accepted.unwrap().0;
            let (peer, local) = (stream.peer_addr().unwrap(), stream.local_addr().unwrap());
            tokio::task::spawn_blocking(move || crate::daemon::supervisor_peer_win::sys::identify(peer, local))
                .await
                .unwrap()
        }
    }
}
