use super::*;
use crate::daemon::session_service::WithPaneEnv as _;
use crate::paired_host::client::{ClientError, Operation, OperationResult};

/// Maps a hub operation onto the daemon's agent-control request.
/// The request id is the one the caller supplied. A lost answer is not given a new id.
pub fn to_agent_control_op(op: &AgentOp) -> Result<AgentControlOp, String> {
    Ok(match op {
        AgentOp::List => AgentControlOp::List,
        AgentOp::Read { session_id } => AgentControlOp::Read {
            session_id: session_id.clone(),
        },
        AgentOp::Send {
            session_id,
            text,
            request_id,
        } => AgentControlOp::Send {
            session_id: session_id.clone(),
            text: text.clone(),
            request_id: Some(request_id.clone()),
            expected_conversation_id: None,
            receipt: true,
        },
        AgentOp::Answer {
            session_id,
            prompt_id,
            screen_revision,
            answer,
            request_id,
        } => {
            let answer: ReferencePromptAnswer = serde_json::from_value(answer.clone())
                .map_err(|error| format!("answer: {error}"))?;
            if !answer.is_single_choice() {
                return Err(
                    "an answer must be exactly one of optionIndex, optionIndices, or customText"
                        .into(),
                );
            }
            AgentControlOp::Answer {
                session_id: session_id.clone(),
                prompt_id: prompt_id.clone(),
                screen_revision: screen_revision.clone(),
                answer,
                request_id: Some(request_id.clone()),
            }
        }
        AgentOp::Stop {
            session_id,
            request_id,
        } => AgentControlOp::Stop {
            session_id: session_id.clone(),
            request_id: Some(request_id.clone()),
        },
        AgentOp::Wait {
            session_id,
            until,
            instance,
            after_revision,
            after,
            timeout_ms,
        } => AgentControlOp::Wait {
            session_id: session_id.clone(),
            until: until.clone(),
            instance: instance.clone(),
            after_revision: after_revision.clone(),
            after: *after,
            timeout_ms: *timeout_ms,
        },
        AgentOp::Events { instance, after } => AgentControlOp::Events {
            instance: instance.clone(),
            after: *after,
        },
        AgentOp::CloseRequest { request_id, age_ms } => AgentControlOp::CloseRequest {
            request_id: request_id.clone(),
            age_ms: *age_ms,
        },
        // A read; its request id only correlates the reply, so a fresh one is minted.
        AgentOp::HostResources => {
            AgentControlOp::HostResources(ferryx_agent_control_proto::HostResourcesPayload {
                request_id: uuid::Uuid::new_v4().to_string(),
            })
        }
    })
}

/// The lane admission gate's reading of this machine: the daemon's shared resource sampler,
/// host-wide, in the shape placement scores. Blocking; `None` only if the shape cannot parse.
pub fn hub_resource_sample() -> Option<ferryx_hub::lanes::placement::ResourceSample> {
    let snapshot = crate::remote::resources_api::sample_host_blocking();
    serde_json::from_value(crate::remote::resources_api::placement_value(snapshot)).ok()
}

/// Text lines from a ferryx transcript parser. Callers that only have a screen use the
/// screen-revision diff in `ferryx_hub::sessions::external` instead.
pub fn history_lines(agent: &str, transcript: &str) -> Vec<String> {
    let turns = match agent {
        "claude" => {
            crate::remote::reference_chat::history_claude::parse_claude_transcript(transcript)
                .unwrap_or_default()
        }
        "codex" => crate::remote::reference_chat::history_parse::parse_codex_transcript(transcript),
        "omo" => {
            let mut titles = std::collections::HashMap::new();
            crate::remote::reference_chat::history_omo::parse_omo_transcript(
                transcript,
                40,
                false,
                &mut titles,
            )
        }
        _ => Vec::new(),
    };
    lines_of(&turns)
}

pub fn lines_of(turns: &[ReferenceTurn]) -> Vec<String> {
    turns
        .iter()
        .flat_map(|turn| {
            turn.parts.iter().filter_map(|part| match part {
                ReferencePart::Text { text, .. } | ReferencePart::Thinking { text, .. } => {
                    Some(text.clone())
                }
                _ => None,
            })
        })
        .filter(|text| !text.trim().is_empty())
        .collect()
}

impl DaemonBridge {
    /// A bridge outside any hub generation.
    pub fn new<L: ferryx_daemon_client::daemon::client::DaemonLifecycle>(
        client: ferryx_daemon_client::daemon::client::DaemonClient<L>,
        gateway: Option<Arc<crate::remote::RemoteGatewayState>>,
    ) -> Self {
        Self {
            client: client
                .with_lifecycle::<ferryx_daemon_client::daemon::client::RegisteredLifecycle>(),
            gateway,
            host: None,
            generation: None,
            sender: crate::agent_control::fence::Sender::Supervisor,
        }
    }

    /// This bridge as the scheduler's for its agent jobs: their pane requests go out without the
    /// supervisor fence, so a job assigned to this computer runs whether or not it holds the lease.
    pub fn for_jobs(&self) -> Self {
        Self {
            client: self.client.clone(),
            gateway: self.gateway.clone(),
            host: self.host.clone(),
            generation: None,
            sender: crate::agent_control::fence::Sender::ScheduledJob,
        }
    }

    /// Attaches the in-process daemon host so automatic account routing can launch panes with
    /// per-account environment overrides.
    pub fn with_host(mut self, host: impl crate::IntoHubDaemonHost) -> Self {
        self.host = Some(host.into_hub_daemon_host());
        self
    }

    /// This bridge for the hub generation whose supervisor state is `runtime` over `pool`.
    pub fn for_generation(
        &self,
        runtime: &ferryx_hub::supervisor::SupervisorRuntime,
        pool: ferryx_hub::goals::SqlitePool,
    ) -> Self {
        Self {
            client: self.client.clone(),
            gateway: self.gateway.clone(),
            host: self.host.clone(),
            generation: Some(BridgeGeneration {
                revocations: Arc::clone(runtime.revocations()),
                pool,
            }),
            sender: self.sender,
        }
    }
}

impl DaemonBridge {
    /// The daemon workspace a pane in `cwd` launches into: the `FERRYX_HUB_WORKSPACE` override
    /// when set, else a daemon-internal workspace registered for `cwd`'s own git top level (or an
    /// existing user-registered project untouched), so a lane's linked worktree or `<state_dir>/role-panes`
    /// passes the daemon root jail without appearing as a user project on phone or desktop.
    pub async fn lane_workspace(&self, cwd: &str) -> Result<String, HubError> {
        let configured = ferryx_hub::hub_env::var("FERRYX_HUB_WORKSPACE").ok();
        self.lane_workspace_with_internal(configured, cwd, false)
            .await
    }

    pub async fn lane_workspace_with(
        &self,
        configured: Option<String>,
        cwd: &str,
    ) -> Result<String, HubError> {
        self.lane_workspace_with_internal(configured, cwd, false)
            .await
    }

    async fn lane_workspace_with_internal(
        &self,
        configured: Option<String>,
        cwd: &str,
        hide_existing: bool,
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
        ferryx_foundation::blocking::run_blocking(move || {
            workspaces
                .register_internal(&root, hide_existing)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| {
            HubError::message(format!(
                "could not register a workspace for lane {cwd}: {error}"
            ))
        })
    }
}

pub fn hub_send_outcome(
    outcome: crate::agent_control::delivery::SendOutcome,
) -> ferryx_hub::goals::SendOutcome {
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
        let (supervisor_fence, supervisor_account, supervisor_id) =
            ferryx_agent_control_proto::fence::wire(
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
                supervisor_id,
            })
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        match response {
            DaemonResponse::AgentControlOk { result } => Ok(result),
            DaemonResponse::Error { message, code, .. } => {
                let code = code.unwrap_or_default();
                let text = format!("{code} {message}");
                Err(match code.as_str() {
                    "UNSUPPORTED" | ferryx_agent_control_proto::CAPABILITY_UNSUPPORTED_CODE => {
                        HubError::Unsupported(text)
                    }
                    _ => HubError::message(text),
                })
            }
            _ => Err(HubError::message(
                "the daemon returned an unexpected agent-control response",
            )),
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
                ferryx_agent_control_proto::delivery::turn_start_deadline(),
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
pub fn log_refusal(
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
    pub async fn deliver_once(
        &self,
        send: &ferryx_hub::agent_control::WorkerSend,
    ) -> ferryx_hub::agent_control::Delivery {
        use ferryx_hub::agent_control::Delivery;
        let deadline = ferryx_agent_control_proto::delivery::turn_start_deadline();
        let op = AgentControlOp::Deliver {
            session_id: send.session_id.clone(),
            text: send.text.clone(),
            request_id: send.request_id.clone(),
            observe_ms: u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
            expected_conversation_id: None,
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
                return Delivery::from_error(
                    Some(refusal.code()),
                    Some(refusal.message().as_str()),
                );
            }
            let revocations = self.generation.as_ref().map_or_else(
                || Arc::new(ferryx_hub::supervisor::delivery::Revocations::default()),
                |generation| Arc::clone(&generation.revocations),
            );
            let fence =
                crate::agent_control::delivery::supervisor_fence(&revocations, &send.request_id);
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
        let (supervisor_fence, supervisor_account, supervisor_id) =
            match crate::agent_control::fence::stamp_for(&op) {
                Ok(fence) => ferryx_agent_control_proto::fence::wire(fence),
                Err(refusal) => {
                    return Delivery::from_error(
                        Some(refusal.code()),
                        Some(refusal.message().as_str()),
                    )
                }
            };
        let request = DaemonRequest::AgentControl {
            request: op,
            host_id: Some(host_id.to_owned()),
            supervisor_fence,
            supervisor_account,
            supervisor_id,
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
    pub async fn paired_claim_moved(
        &self,
        request_id: &str,
    ) -> Option<ferryx_hub::agent_control::Delivery> {
        let generation = self.generation.as_ref()?;
        let error =
            match ferryx_hub::supervisor::claim_still_current(&generation.pool, request_id).await {
                Ok(()) => return None,
                // Not a supervisor dispatch (a lane oversight reminder, an owner send): nothing to
                // re-check, it goes as it always did.
                Err(ferryx_hub::supervisor::SupervisorError::NotFound {
                    kind: "dispatch", ..
                }) => return None,
                Err(error) => error,
            };
        if matches!(
            error,
            ferryx_hub::supervisor::SupervisorError::NotClaimable { .. }
        ) {
            generation.revocations.revoke([request_id]);
        }
        tracing::info!(request_id, %error, "a paired send was refused: its claim is no longer current");
        Some(ferryx_hub::agent_control::Delivery::Refused {
            code: ferryx_hub::agent_control::RefusalCode::new(
                ferryx_hub::supervisor::dispatcher::BUSY_PANE_REFUSAL,
            )
            .with_message(Some(&format!(
                "{}: {error}",
                ferryx_hub::supervisor::delivery::SEND_REVOKED
            ))),
        })
    }
}

impl DaemonBridge {
    /// [`lane_launch::settle_new_pane`] against the in-process gateway. Nothing to settle
    /// (no hub-created worktree for claude, no pinned model) needs no gateway; anything else
    /// does, and a hub outside the daemon holds the pane instead.
    pub async fn settle_lane_pane(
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
            return Err(
                "this hub runs outside the daemon, so it cannot watch the new lane pane".to_owned(),
            );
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
pub fn remote_key(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    url.strip_suffix(".git").unwrap_or(url).to_ascii_lowercase()
}

impl DaemonBridge {
    pub async fn paired(
        &self,
        host: &crate::paired_host::inventory::HostView,
        operation: Operation,
    ) -> Result<OperationResult, HubError> {
        self.paired_operation(host, operation)
            .await
            .map_err(|error| paired_error(host, &error))
    }

    /// Like [`Self::paired`], for a caller that acts on the refusal's code.
    async fn paired_operation(
        &self,
        host: &crate::paired_host::inventory::HostView,
        operation: Operation,
    ) -> Result<OperationResult, ClientError> {
        let request = crate::paired_host::client::OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation,
        };
        self.client
            .paired_host_operation(request)
            .await
            .map(|response| response.result)
    }
}

fn paired_error(host: &crate::paired_host::inventory::HostView, error: &ClientError) -> HubError {
    HubError::message(format!("{} paired host {}", error.code, host.host_id))
}

/// Creates a session that names its opener. A host from before that key existed is refused before
/// anything is sent, and starts the session without it.
pub async fn create_opened_session<S, Sent>(
    mut request: crate::remote::machine_protocol::CreateSessionRequest,
    send: S,
) -> Result<OperationResult, ClientError>
where
    S: Fn(Operation) -> Sent,
    Sent: std::future::Future<Output = Result<OperationResult, ClientError>>,
{
    let created = send(Operation::CreateSession {
        request: request.clone(),
    })
    .await;
    match created {
        Err(error)
            if error.code == ferryx_hub::agent_control::PAIRED_HOST_CAPABILITY_UNAVAILABLE =>
        {
            request.opener = None;
            send(Operation::CreateSession { request }).await
        }
        created => created,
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
pub fn lane_agent(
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
            profile: None,
            request_id: hub_spawn_request_id(),
        };
        let (supervisor_fence, supervisor_account, supervisor_id) =
            ferryx_agent_control_proto::fence::wire(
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
                supervisor_id,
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
                let hold = self
                    .settle_lane_pane(agent.id, &session_id, cwd, lane)
                    .await
                    .err();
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
            return Err(HubError::message(format!(
                "{cwd} has no origin remote to match on a paired host"
            )));
        }
        let host = self
            .client
            .paired_host_list()
            .await
            .map_err(|error| HubError::message(error.message))?
            .into_iter()
            .find(|host| host.host_id == host_id)
            .ok_or_else(|| HubError::message(format!("no paired host is named {host_id}")))?;
        let OperationResult::Projects(projects) = self.paired(&host, Operation::Projects).await?
        else {
            return Err(HubError::message(
                "the paired host answered projects with another result",
            ));
        };
        let wanted = remote_key(&origin);
        let workspace_id = projects
            .projects
            .iter()
            .find(|project| {
                project.metadata.availability == m::Availability::Ready
                    && project
                        .metadata
                        .git_remote
                        .as_deref()
                        .is_some_and(|url| remote_key(url) == wanted)
            })
            .map(|project| project.remote_workspace_id.clone())
            .ok_or_else(|| {
                HubError::message(format!("{host_id} has no ready project for {origin}"))
            })?;
        let worktree = m::WorktreeIdentity {
            ws_id: workspace_id.clone(),
            slug: format!("lane-{lane_key}"),
        };
        let created = self
            .paired_operation(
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
            if error.code != "WORKTREE_EXISTS" {
                return Err(paired_error(&host, &error));
            }
        }
        let request = m::CreateSessionRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            workspace_id,
            worktree: Some(worktree),
            worktree_path: None,
            cols: 100,
            rows: 32,
            inherit_from_session_id: None,
            cwd_relative: None,
            startup: m::Startup::Shell,
            shell: None,
            opener: Some(m::SessionOpener::Supervisor),
        };
        let created =
            create_opened_session(request, |operation| self.paired_operation(&host, operation))
                .await
                .map_err(|error| paired_error(&host, &error))?;
        let OperationResult::CreateSession(session) = created else {
            return Err(HubError::message(
                "the paired host answered create session with another result",
            ));
        };
        Ok(ferryx_hub::agent_control::RemotePane {
            session_id: session.target.session_id,
            cwd: session.cwd,
        })
    }

    async fn launch_pane(&self, cwd: &str, command: &[String]) -> Result<String, HubError> {
        let workspace = self.lane_workspace(cwd).await?;
        let shell = if command.is_empty() {
            None
        } else {
            Some(command.join(" "))
        };
        let options = crate::daemon::session_service::SpawnOptions {
            worktree: None,
            cwd: Some(cwd.to_owned()),
            cols: 100,
            rows: 32,
            shell,
        };
        // Only an owner chain switches the account; an empty one keeps the daemon's default env.
        if let Some(pane) = automatic_account_pane(command).await {
            if let Some(host) = self.host.as_ref() {
                return host
                    .spawn_pane_with_env(
                        &hub_spawn_request_id(),
                        &workspace,
                        options.with_pane_env(pane),
                    )
                    .await
                    .map_err(HubError::message);
            }
            tracing::warn!("automatic account routing needs the in-process session service; launching on the default account");
        }
        self.client
            .spawn_terminal(hub_spawn_request_id(), workspace, options)
            .await
            .map_err(|error| HubError::message(error.to_string()))
    }
}

/// The account an automatic hub launch of `command` runs under, chosen by the owner-chain round
/// robin (`crate::agent_accounts::routing`) and audited in the hub database. `None` keeps the
/// daemon's default environment: a command that is not Claude/Codex, an empty owner chain, or
/// any routing failure (logged). Model pins are not consulted or changed here.
pub async fn automatic_account_pane(
    command: &[String],
) -> Option<crate::daemon::session_service::PaneSpawnOptions> {
    use crate::agent_accounts::{routing, AgentAccountStore};
    let provider = crate::agent_accounts::AccountProvider::from_command(command)?;
    let store = AgentAccountStore::from_env().ok()?;
    let loaded = {
        let store = store.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            store
                .load()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
    };
    let file = match loaded {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!(%error, "agent accounts were not read; launching on the default account");
            return None;
        }
    };
    let owner_chain = file
        .fallback_chains
        .get(&provider)
        .cloned()
        .unwrap_or_default();
    if ferryx_hub::spend_guard::account_fallback_chain(provider.as_str(), &owner_chain).is_empty() {
        return None;
    }
    let pool = supervisor_view().map(|(hub, _)| hub.pool.clone());
    let cursor = match &pool {
        Some(pool) => ferryx_hub::account_routing::read_cursor(pool, provider.as_str())
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "account routing cursor was not read; starting at 0");
                0
            }),
        None => 0,
    };
    let now_ms = crate::agent_accounts::now_ms();
    let selected = match routing::select_automatic_account(
        provider,
        &file.profiles,
        &owner_chain,
        cursor,
        now_ms,
    ) {
        Ok(Some(selected)) => selected,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(
                code = error.code(),
                provider = provider.as_str(),
                "no chain account was selected; launching on the default account"
            );
            return None;
        }
    };
    let account_id = selected.account_id.clone();
    let home = ferryx_foundation::blocking::run_blocking(move || {
        store
            .resolve_account_home(&account_id)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await;
    let home = match home {
        Ok(home) => home,
        Err(error) => {
            tracing::warn!(%error, "the selected account home was not resolved; launching on the default account");
            return None;
        }
    };
    if let Some(pool) = &pool {
        let selection = ferryx_hub::account_routing::AccountSelection {
            provider: provider.as_str(),
            lane_id: None,
            from_account_id: None,
            to_account_id: &selected.account_id,
            reason: selected.reason,
            next_cursor: selected.next_cursor,
        };
        if let Err(error) = ferryx_hub::account_routing::record_selection(
            pool,
            selection,
            i64::try_from(now_ms).unwrap_or(i64::MAX),
        )
        .await
        {
            tracing::warn!(%error, "account routing audit was not recorded");
        }
    }
    Some(crate::daemon::session_service::PaneSpawnOptions {
        account_id: Some(selected.account_id),
        resolved_account_home: Some(home),
        ..Default::default()
    })
}

/// A fresh daemon spawn request id for each pane the hub launches. The daemon treats a reused
/// id as a retry of the same spawn (session_service `handle_spawn`): with the same options it
/// returns the live pane it already made, with other options it refuses. One id per process
/// therefore gave a second supervisor goal the first goal's pane, or refused its launch.
pub fn hub_spawn_request_id() -> String {
    format!(
        "hub-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    )
}

impl DaemonBridge {
    /// One agent-control request to this machine's daemon for the pane sessions, stamped as its
    /// sender is ([`crate::agent_control::fence::stamp_as`]).
    async fn pane_control(
        &self,
        request: AgentControlOp,
    ) -> Result<Value, ferryx_hub::supervisor::pane_host::PaneError> {
        use ferryx_hub::supervisor::pane_host::{PaneError, PANE_HOST_FAILED};
        let (supervisor_fence, supervisor_account, supervisor_id) =
            ferryx_agent_control_proto::fence::wire(
                crate::agent_control::fence::stamp_as(self.sender, &request).map_err(
                    |refusal| PaneError::new(refusal.code(), refusal.message().to_string()),
                )?,
            );
        let response = self
            .client
            .send_request(DaemonRequest::AgentControl {
                request,
                host_id: None,
                supervisor_fence,
                supervisor_account,
                supervisor_id,
            })
            .await
            .map_err(|error| PaneError::new(PANE_HOST_FAILED, error.to_string()))?;
        match response {
            DaemonResponse::AgentControlOk { result } => Ok(result),
            DaemonResponse::Error { message, code, .. } => Err(PaneError::new(
                code.as_deref().unwrap_or(PANE_HOST_FAILED),
                message,
            )),
            _ => Err(PaneError::new(
                PANE_HOST_FAILED,
                "the daemon returned an unexpected agent-control response",
            )),
        }
    }

    /// Records that `session_id` runs on the private folder of `launch`, then removes the
    /// older versions of that folder no listed pane runs on any more (`agent_home`). A folder
    /// whose panes cannot be read, or a list the daemon does not give, is kept.
    async fn claim_private_folder(
        &self,
        launch: &ferryx_hub::supervisor::pane_host::PaneLaunch,
        session_id: &str,
    ) {
        let Some(private) = private_agent(launch) else {
            return;
        };
        private_panes::launched(session_id, private.home.clone());
        let id = session_id.to_owned();
        let versions = ferryx_foundation::blocking::run_blocking(move || {
            if let Err(error) = private.claim(&id) {
                tracing::warn!(%error, "a pane's use of its private agent folder was not recorded");
            }
            Ok(private.unused_versions())
        })
        .await
        .unwrap_or_default();
        if versions.is_empty() {
            return;
        }
        let Ok(listed) = self.pane_control(AgentControlOp::List).await else {
            return;
        };
        let live: std::collections::HashSet<&str> = listed
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|entry| entry.get("running").and_then(Value::as_bool) != Some(false))
            .filter_map(|entry| entry.get("sessionId").and_then(Value::as_str))
            .collect();
        for (dir, panes) in versions {
            let Some(panes) = panes else {
                continue;
            };
            if panes.iter().any(|pane| live.contains(pane.as_str())) {
                continue;
            }
            super::agent_login::unwatch(&dir);
            let removed = ferryx_foundation::blocking::run_blocking(move || {
                std::fs::remove_dir_all(&dir)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await;
            if let Err(error) = removed {
                tracing::warn!(%error, "an unused private agent folder was not removed");
            }
        }
    }

    /// Whether the pane `session_id` is still listed by the daemon.
    async fn pane_listed(
        &self,
        session_id: &str,
    ) -> Result<bool, ferryx_hub::supervisor::pane_host::PaneError> {
        let listed = self.pane_control(AgentControlOp::List).await?;
        Ok(listed
            .get("sessions")
            .and_then(Value::as_array)
            .is_some_and(|sessions| {
                sessions.iter().any(|entry| {
                    entry.get("sessionId").and_then(Value::as_str) == Some(session_id)
                        && entry.get("running").and_then(Value::as_bool) != Some(false)
                })
            }))
    }

    /// A message through the daemon's queue: `request` is a [`pane_send_request`].
    async fn pane_send(
        &self,
        request: AgentControlOp,
    ) -> ferryx_hub::supervisor::pane_host::Handover {
        pane_handover(self.pane_control(request).await)
    }
}

/// The daemon request that queues `text` for the pane `session_id` under `request_id`.
pub fn pane_send_request(
    session_id: &str,
    request_id: &str,
    text: &str,
    conversation: Option<&str>,
    mode: ferryx_agent_control_proto::SendMode,
) -> AgentControlOp {
    AgentControlOp::ScheduledSend(ferryx_agent_control_proto::ScheduledSendPayload {
        request_id: request_id.to_owned(),
        session_id: session_id.to_owned(),
        text: text.to_owned(),
        mode,
        expected_conversation_id: conversation.map(str::to_owned),
        // The hub closes an unanswered id and sends it again: it is typed only when recorded.
        receipt: true,
    })
}

/// The daemon request of [`DaemonBridge`]'s steer: typed into the running turn now, as a person
/// typing it would, never after the interrupt key (which would stop that turn and lose both
/// messages' answers). A pane that cannot take it now (a booting agent, an open prompt) refuses
/// it with the reason and keeps nothing, so the message waits in the hub as one of its own.
pub fn steer_request(
    session_id: &str,
    request_id: &str,
    text: &str,
    conversation: Option<&str>,
) -> AgentControlOp {
    pane_send_request(
        session_id,
        request_id,
        text,
        conversation,
        ferryx_agent_control_proto::SendMode::Now,
    )
}

/// What became of a scheduled send, from the daemon's reply. An answer that cannot be read may
/// mean bytes reached the pane: it is unknown, never refused.
pub fn pane_handover(
    reply: Result<Value, ferryx_hub::supervisor::pane_host::PaneError>,
) -> ferryx_hub::supervisor::pane_host::Handover {
    use ferryx_hub::supervisor::pane_host::{Handover, PANE_HOST_FAILED};
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let reply = match reply {
        Ok(reply) => reply,
        Err(error)
            if error
                .code
                .contains(ferryx_hub::agent_control::OPERATION_OUTCOME_UNKNOWN) =>
        {
            return Handover::Unknown {
                code: error.code,
                message: error.message,
            }
        }
        // The daemon answered with a refusal: nothing was typed.
        Err(error) if error.code != PANE_HOST_FAILED => {
            return Handover::Refused {
                code: error.code,
                message: error.message,
            }
        }
        Err(error) => {
            return Handover::Unknown {
                code: error.code,
                message: error.message,
            }
        }
    };
    let delivery = reply.get("delivery").cloned().unwrap_or(Value::Null);
    match delivery.get("state").and_then(Value::as_str) {
        Some("sent") => Handover::Typed,
        Some("queued") => Handover::Queued {
            reason: text(&delivery, "reason"),
        },
        Some("failed") => Handover::Refused {
            code: text(&delivery, "code"),
            message: text(&delivery, "message"),
        },
        Some("unknown") => Handover::Unknown {
            code: text(&delivery, "code"),
            message: text(&delivery, "message"),
        },
        _ => Handover::Unknown {
            code: PANE_HOST_FAILED.to_owned(),
            message: format!("the daemon's answer to a send could not be read: {reply}"),
        },
    }
}

/// The daemon session of the pane whose own credential a core tool call carries (decision 3),
/// or `None` for any other request, an unknown credential or a hub without pane sessions. The
/// daemon admits such a call from a pane process only when the caller runs in that pane.
pub async fn work_credential_pane(envelope: &Value) -> Option<String> {
    let credential = envelope
        .get(ferryx_hub::supervisor::core_tools::ENVELOPE_KEY)?
        .get("credential")?
        .as_str()?;
    ferryx_hub::supervisor::pane_host::installed()?
        .pane_of_credential(credential)
        .await
}

/// The folder whose workspace a pane opens in: the hub's role-pane folder for the panes of the
/// supervisor's sessions that work in it (the owner's memory folder, a channel's private folder),
/// so no hub-internal folder becomes a project of its own (E2E-5); else the pane's own folder.
fn pane_workspace_root(launch: &ferryx_hub::supervisor::pane_host::PaneLaunch) -> String {
    use ferryx_hub::supervisor::pane_host::PaneRole;
    if matches!(launch.role, PaneRole::Supervisor | PaneRole::Channel) {
        if let Some(root) = hub_folder_root(launch) {
            return root.to_string_lossy().into_owned();
        }
    }
    launch.cwd.clone()
}

/// The hub's role-pane folder when `launch` works inside it: a folder the hub made and writes
/// into, never the owner's own.
fn hub_folder_root(
    launch: &ferryx_hub::supervisor::pane_host::PaneLaunch,
) -> Option<std::path::PathBuf> {
    ferryx_hub::supervisor::pane_host::installed()
        .map(|launcher| launcher.role_root())
        .filter(|root| std::path::Path::new(&launch.cwd).starts_with(root))
}

/// LV-1, D-2: whether the pane's agent starts without its first-run question about the folder,
/// trusting it for this run only (the agent's own per-run flag; nothing is recorded in its
/// configuration). Every pane the hub starts works in a folder the hub made or the owner gave it:
/// the supervisor's and a channel's in the hub's role-pane folder, a worker in the worktree the
/// hub made for its goal or in the lane folder the owner registered, a scheduled job in the
/// folder the owner set for it. A role pane outside the role-pane folder and a pane like one the
/// owner opens himself (no role) keep the agent's question.
fn trusts_folder(launch: &ferryx_hub::supervisor::pane_host::PaneLaunch) -> bool {
    use ferryx_hub::supervisor::pane_host::PaneRole;
    match launch.role {
        PaneRole::Supervisor | PaneRole::Channel => hub_folder_root(launch).is_some(),
        PaneRole::Worker | PaneRole::Job => true,
        PaneRole::Ordinary => false,
    }
}

/// The private agent folder of `launch` (B2-2), when it runs maho for someone else.
/// The panes this hub process launched with a private agent folder, by daemon session id: only
/// their close syncs the logins. A pane launched by an earlier hub process is not here; its
/// login changes still reach the owner through the folder watcher and the next launch's sync.
mod private_panes {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock, PoisonError};

    fn panes() -> &'static Mutex<HashMap<String, PathBuf>> {
        static PANES: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
        PANES.get_or_init(Mutex::default)
    }

    /// `session_id` runs on the private folder `home`.
    pub(super) fn launched(session_id: &str, home: PathBuf) {
        panes()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session_id.to_owned(), home);
    }

    /// The private folder `session_id` ran on, when it was such a pane; it is one no longer.
    pub(super) fn closed(session_id: &str) -> Option<PathBuf> {
        panes()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session_id)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn only_a_pane_launched_with_a_private_folder_syncs_at_its_close_once() {
            super::launched("pane-private", "home-v1".into());
            assert_eq!(
                super::closed("pane-owner"),
                None,
                "an owner pane never syncs"
            );
            assert_eq!(super::closed("pane-private"), Some("home-v1".into()));
            assert_eq!(
                super::closed("pane-private"),
                None,
                "a second close syncs nothing"
            );
        }
    }
}

fn private_agent(
    launch: &ferryx_hub::supervisor::pane_host::PaneLaunch,
) -> Option<super::agent_home::PrivateAgent> {
    let role_root = ferryx_hub::supervisor::pane_host::installed()?.role_root();
    super::agent_home::PrivateAgent::of(launch, &role_root)
}

/// The launch profile the daemon applies to a pane, from the hub's launch.
pub fn pane_profile(
    launch: &ferryx_hub::supervisor::pane_host::PaneLaunch,
) -> Option<ferryx_agent_control_proto::LaunchProfile> {
    use ferryx_agent_control_proto::{
        LaunchMcpServer, LaunchPermission, LaunchProfile, LaunchRole,
    };
    use ferryx_hub::supervisor::pane_host::{PanePermission, PaneRole};
    let (env, mut hub_env) = split_hub_env(&launch.env);
    hub_env.trust_folder = trusts_folder(launch);
    // B2-2: a pane run for someone other than the owner gets none of his own agent configuration:
    // its launch flags, and for maho a private agent folder (`agent_home`).
    hub_env.isolated = launch.memory.runs_for_others();
    let private = private_agent(launch);
    hub_env.private_agent = private.as_ref().map(|private| private.env(&launch.cwd));
    // The hub's own tool servers keep working as the owner's, whatever home the agent has.
    let owner_home = private
        .as_ref()
        .map(|private| private.owner_home_variables())
        .unwrap_or_default();
    Some(LaunchProfile {
        role: match launch.role {
            PaneRole::Supervisor => LaunchRole::Supervisor,
            PaneRole::Channel => LaunchRole::Channel,
            PaneRole::Worker => LaunchRole::Worker,
            PaneRole::Job => LaunchRole::Job,
            PaneRole::Ordinary => return None,
        },
        instructions_file: launch
            .instructions_file
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        mcp_servers: launch
            .mcp_servers
            .iter()
            .map(|server| LaunchMcpServer {
                name: server.name.clone(),
                command: server.command.clone(),
                args: server.args.clone(),
                env: server
                    .env
                    .iter()
                    .cloned()
                    .chain(owner_home.iter().cloned())
                    .collect(),
            })
            .collect(),
        permission: launch
            .permission
            .map(|permission| match permission {
                PanePermission::Supervised => LaunchPermission::Supervised,
                PanePermission::AutoAcceptEdits => LaunchPermission::AutoAcceptEdits,
                PanePermission::Auto => LaunchPermission::Auto,
                PanePermission::FullAccess => LaunchPermission::FullAccess,
                PanePermission::ReadOnly => LaunchPermission::ReadOnly,
            })
            .filter(|permission| asks_permission(&launch.agent, *permission)),
        env,
        hub_env,
        vault: launch.vault,
    })
}

/// Decision 2: an agent is asked only for a permission mode it has; without one it runs in its
/// normal mode, still under the command guard. Read-only is always asked: a pane that needs it
/// (a webhook pane) is refused when the agent lacks it, never started without it.
fn asks_permission(agent: &str, permission: ferryx_agent_control_proto::LaunchPermission) -> bool {
    permission == ferryx_agent_control_proto::LaunchPermission::ReadOnly
        || ferryx_terminal_runtime::launch_startup::takes_permission(agent, permission)
}

/// The variables of a hub launch the daemon applies as they are (decision 1), split from the
/// rest of its environment: the command guard's (`PATH` prefix, run id, bash functions), the
/// agent's memory folder and its account home. `FERRYX_SESSION_ID` is dropped: the daemon sets
/// the pane's own. What remains goes as a launch profile variable, delivered in a file.
fn split_hub_env(
    env: &std::collections::BTreeMap<String, String>,
) -> (
    std::collections::BTreeMap<String, String>,
    ferryx_agent_control_proto::HubPaneEnv,
) {
    use ferryx_agent_control_proto::{PaneAccountHome, GUARD_RUN_VARIABLE, MEMORY_HOME_VARIABLE};
    let mut hub = ferryx_agent_control_proto::HubPaneEnv::default();
    let mut rest = std::collections::BTreeMap::new();
    for (name, value) in env {
        let function = name
            .strip_prefix("BASH_FUNC_")
            .and_then(|rest| rest.strip_suffix("%%"));
        match name.as_str() {
            // The launcher puts the guard's folder first on the search path it was given.
            "PATH" => {
                hub.path_prefix = std::env::split_paths(value)
                    .next()
                    .map(|dir| dir.to_string_lossy().into_owned());
            }
            GUARD_RUN_VARIABLE => hub.guard_run = Some(value.clone()),
            MEMORY_HOME_VARIABLE => hub.memory_home = Some(value.clone()),
            "FERRYX_SESSION_ID" => {}
            _ => match (function, PaneAccountHome::from_variable(name, value)) {
                (Some(function), _) => {
                    hub.bash_functions
                        .insert(function.to_owned(), value.clone());
                }
                (None, Some(home)) => hub.account_home = Some(home),
                (None, None) => {
                    rest.insert(name.clone(), value.clone());
                }
            },
        }
    }
    (rest, hub)
}

/// The agents installed on this computer, found the way the app's agent list finds them
/// (`cmd_agents_detect`): the command a pane spawn of the agent runs, looked up on the search path.
/// The supervisor's default agent comes first, so work that names none starts there.
fn installed_agents() -> Vec<&'static crate::agent_detect::registry::AgentSpec> {
    use crate::agent_detect::registry;
    let mut ids: Vec<&'static str> = registry::ids().collect();
    ids.sort_by_key(|id| *id != ferryx_hub::supervisor::pane_session::DEFAULT_AGENT);
    ids.into_iter()
        .filter_map(registry::by_id)
        .filter(|spec| agent_presence(spec) == ferryx_scope::agent_discovery::AgentPresence::Found)
        .collect()
}

/// Whether `spec` is on this computer, by the app's agent-list detection: the command a pane
/// spawn of the agent runs, looked up on the search path. Blocks on the login shell once.
fn agent_presence(
    spec: &crate::agent_detect::registry::AgentSpec,
) -> ferryx_scope::agent_discovery::AgentPresence {
    use ferryx_scope::agent_discovery::{agent_presence, AgentPresence};
    spec.command_names
        .first()
        .map_or(AgentPresence::Missing, |command| agent_presence(command))
}

/// One installed agent as delegated work sees it: unavailable with the reason
/// [`ferryx_hub::supervisor::pane_host::PaneHost::check_agent`] gives when it cannot run in a pane.
fn listed_agent(
    spec: &crate::agent_detect::registry::AgentSpec,
    refusal: Option<ferryx_hub::supervisor::pane_host::PaneError>,
) -> ferryx_hub::supervisor::orchestration::HarnessInfo {
    use crate::agent_detect::registry::{self, LaunchCapability};
    ferryx_hub::supervisor::orchestration::HarnessInfo {
        id: spec.id.to_owned(),
        label: spec.display_name.to_owned(),
        available: refusal.is_none(),
        unavailable_reason: refusal.map(|refusal| refusal.message),
        // A correction is typed into the pane's running turn, whatever the agent.
        steer: true,
        resume: registry::resume_plan(spec.id).is_some(),
        images: false,
        mcp: registry::launch_capability(spec.id, LaunchCapability::PerLaunchMcp),
        // Any model `lane_launch::model_args` can pass; the launch refuses the others.
        models: Vec::new(),
        permissions: Vec::new(),
        efforts: Vec::new(),
    }
}

#[async_trait]
impl ferryx_hub::supervisor::pane_host::PaneHost for DaemonBridge {
    fn check_agent(
        &self,
        agent: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), ferryx_hub::supervisor::pane_host::PaneError> {
        use crate::agent_detect::registry::{self, LaunchCapability};
        use ferryx_hub::supervisor::pane_host::{
            PaneError, AGENT_UNSUPPORTED, LAUNCH_CHOICE_UNSUPPORTED,
        };
        if registry::by_id(agent).is_none() {
            return Err(PaneError::new(
                AGENT_UNSUPPORTED,
                format!("{agent} is not an agent Ferryx knows"),
            ));
        }
        if !registry::launch_capability(agent, LaunchCapability::TurnEndSignal) {
            return Err(PaneError::new(
                AGENT_UNSUPPORTED,
                format!("{agent} gives no turn-end signal Ferryx observed, so a message's result could never be known"),
            ));
        }
        if let Some(model) = model {
            if ferryx_hub::supervisor::lane_launch::model_args(agent, model).is_none() {
                return Err(PaneError::new(
                    LAUNCH_CHOICE_UNSUPPORTED,
                    format!("{agent} cannot be started on the model {model}"),
                ));
            }
        }
        if let Some(effort) = effort {
            return Err(PaneError::new(
                LAUNCH_CHOICE_UNSUPPORTED,
                format!("{agent} has no launch flag Ferryx knows for the effort {effort}"),
            ));
        }
        Ok(())
    }

    fn check_read_only(
        &self,
        agent: &str,
    ) -> Result<(), ferryx_hub::supervisor::pane_host::PaneError> {
        use crate::agent_detect::registry::{self, LaunchCapability};
        use ferryx_hub::supervisor::pane_host::{PaneError, AGENT_UNSUPPORTED};
        if registry::launch_capability(agent, LaunchCapability::ReadOnly) {
            return Ok(());
        }
        Err(PaneError::new(
            AGENT_UNSUPPORTED,
            format!("webhook text runs read-only, and {agent} has no proven read-only launch"),
        ))
    }

    fn check_isolated(
        &self,
        agent: &str,
        with_tools: bool,
    ) -> Result<(), ferryx_hub::supervisor::pane_host::PaneError> {
        use crate::agent_detect::registry::{self, LaunchCapability};
        use ferryx_hub::supervisor::pane_host::{PaneError, AGENT_UNSUPPORTED};
        let capability = if with_tools {
            LaunchCapability::IsolatedWithMcp
        } else {
            LaunchCapability::Isolated
        };
        if registry::launch_capability(agent, capability) {
            return Ok(());
        }
        Err(PaneError::new(
            AGENT_UNSUPPORTED,
            ferryx_hub::supervisor::pane_host::isolation_refusal(agent, with_tools),
        ))
    }

    async fn agents(
        &self,
    ) -> Result<
        Vec<ferryx_hub::supervisor::orchestration::HarnessInfo>,
        ferryx_hub::supervisor::pane_host::PaneError,
    > {
        use ferryx_hub::supervisor::pane_host::{PaneError, PANE_HOST_FAILED};
        let installed = tokio::task::spawn_blocking(installed_agents)
            .await
            .map_err(|error| {
                PaneError::new(
                    PANE_HOST_FAILED,
                    format!("the installed agents were not listed: {error}"),
                )
            })?;
        Ok(installed
            .into_iter()
            .map(|spec| listed_agent(spec, self.check_agent(spec.id, None, None).err()))
            .collect())
    }

    async fn account_env(
        &self,
        agent: &str,
        account: &str,
    ) -> Result<Vec<(String, String)>, ferryx_hub::supervisor::pane_host::PaneError> {
        use ferryx_hub::supervisor::orchestration::AgentAccounts as _;
        use ferryx_hub::supervisor::pane_host::{PaneError, AGENT_UNSUPPORTED, PANE_HOST_FAILED};
        let (agent, account) = (agent.to_owned(), account.to_owned());
        tokio::task::spawn_blocking(move || {
            super::orchestration::StoredAccounts.env(&agent, &account)
        })
        .await
        .map_err(|error| PaneError::new(PANE_HOST_FAILED, error.to_string()))?
        .map_err(|why| PaneError::new(AGENT_UNSUPPORTED, why))
    }

    async fn launch(
        &self,
        launch: &ferryx_hub::supervisor::pane_host::PaneLaunch,
    ) -> Result<
        ferryx_hub::supervisor::pane_host::LaunchedPane,
        ferryx_hub::supervisor::pane_host::PaneError,
    > {
        use ferryx_hub::supervisor::pane_host::{
            LaunchedPane, PaneError, AGENT_UNSUPPORTED, PANE_HOST_FAILED,
        };
        // The scheduler's bridge opens only job panes, and those without the vault or the
        // supervisor's tools: it sends without the supervisor's lease.
        if self.sender == crate::agent_control::fence::Sender::ScheduledJob
            && (launch.role != ferryx_hub::supervisor::pane_host::PaneRole::Job
                || launch.vault
                || !launch.mcp_servers.is_empty())
        {
            return Err(PaneError::new(
                PANE_HOST_FAILED,
                "the scheduler opens only job panes without the vault or the supervisor's tools",
            ));
        }
        let spec = crate::agent_detect::registry::by_id(&launch.agent).ok_or_else(|| {
            PaneError::new(
                AGENT_UNSUPPORTED,
                format!("{} is not an agent Ferryx knows", launch.agent),
            )
        })?;
        // Refused only on a sure miss: when the login shell's PATH is not known, the pane opens
        // and its shell decides. Every role is checked (M-4): a supervisor, worker or job pane
        // whose agent is gone would otherwise open a shell that never answers.
        if tokio::task::spawn_blocking(move || agent_presence(spec))
            .await
            .map_err(|error| PaneError::new(PANE_HOST_FAILED, error.to_string()))?
            == ferryx_scope::agent_discovery::AgentPresence::Missing
        {
            return Err(PaneError::new(
                ferryx_hub::supervisor::pane_host::AGENT_NOT_INSTALLED,
                format!(
                    "{} is not installed on this computer (its command {} is not on the PATH). Install it, then send the message again: this one is not kept",
                    spec.display_name,
                    spec.command_names.first().copied().unwrap_or(spec.id)
                ),
            ));
        }
        let private_pane = launch.memory.runs_for_others()
            && launch.agent == ferryx_hub::supervisor::pane_host::MEMORY_AGENT;
        if private_pane {
            // Never started on the owner's own agent folder: without its private one it does
            // not start at all.
            let private = private_agent(launch).ok_or_else(|| {
                PaneError::new(
                    PANE_HOST_FAILED,
                    "the pane's private agent folder has no place: the hub's role-pane folder or the owner's agent folder is unknown",
                )
            })?;
            let cwd = launch.cwd.clone();
            let resume = launch.resume.clone();
            let model = launch.model.clone();
            let refusal = ferryx_foundation::blocking::run_blocking(move || {
                let logins = private
                    .prepare(&cwd, resume.as_deref())
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                // A refresh on either side reaches the other while the pane lives.
                super::agent_login::watch(&private.owner, &private.home)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                Ok(super::agent_login::no_login(
                    &logins,
                    &private.home,
                    model.as_deref(),
                ))
            })
            .await
            .map_err(|error| {
                PaneError::new(
                    PANE_HOST_FAILED,
                    format!("the pane's private agent folder could not be made: {error}"),
                )
            })?;
            if let Some(reason) = refusal {
                return Err(PaneError::new(AGENT_UNSUPPORTED, reason));
            }
        }
        let hide_existing = hub_folder_root(launch).is_some();
        // The override names a project's workspace; the hub's own folders lie outside it.
        let configured = (!hide_existing)
            .then(|| ferryx_hub::hub_env::var("FERRYX_HUB_WORKSPACE").ok())
            .flatten();
        let workspace = self
            .lane_workspace_with_internal(configured, &pane_workspace_root(launch), hide_existing)
            .await
            .map_err(|error| PaneError::new(PANE_HOST_FAILED, error.to_string()))?;
        let mut args = Vec::new();
        let command = match &launch.resume {
            Some(conversation) => {
                args.extend(spec.resume_args.iter().map(|arg| (*arg).to_owned()));
                args.push(conversation.clone());
                Some(spec.resume_program.to_owned())
            }
            None => None,
        };
        if let Some(model) = &launch.model {
            args.extend(
                ferryx_hub::supervisor::lane_launch::model_args(&launch.agent, model)
                    .unwrap_or_default(),
            );
        }
        args.extend(launch.args.iter().cloned());
        let result = self
            .pane_control(AgentControlOp::Spawn {
                agent: launch.agent.clone(),
                cwd: launch.cwd.clone(),
                workspace_id: Some(workspace),
                parent_session_id: None,
                name: Some(launch.title.clone()),
                prompt: launch.prompt.clone(),
                command,
                args,
                profile: pane_profile(launch),
                request_id: launch.launch_request.clone(),
            })
            .await?;
        let session_id = result
            .get("session")
            .and_then(|session| session.get("sessionId"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                PaneError::new(
                    PANE_HOST_FAILED,
                    "the daemon's agent spawn named no session",
                )
            })?
            .to_owned();
        if private_pane {
            self.claim_private_folder(launch, &session_id).await;
        }
        Ok(LaunchedPane {
            session_id,
            agent: launch.agent.clone(),
        })
    }

    async fn read(
        &self,
        session_id: &str,
    ) -> Result<
        Option<ferryx_hub::supervisor::pane_host::PaneReading>,
        ferryx_hub::supervisor::pane_host::PaneError,
    > {
        use ferryx_hub::supervisor::pane_host::{PaneActivity, PaneReading};
        let reply = match self
            .pane_control(AgentControlOp::Read {
                session_id: session_id.to_owned(),
            })
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                return if self.pane_listed(session_id).await? {
                    Err(error)
                } else {
                    Ok(None)
                }
            }
        };
        let entry = reply.get("session").cloned().unwrap_or(Value::Null);
        let text = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
        // Q-1: a prompt whose shape does not fit is told, never taken for "no prompt".
        let prompt = ferryx_hub::supervisor::pane_prompt::OpenPrompt::of(&reply)
            .map_err(|error| tracing::error!(%error, %session_id, "a pane's open prompt could not be read; a reply to it waits as a message"))
            .ok()
            .flatten();
        Ok(Some(PaneReading {
            running: entry
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            agent_present: entry.get("agentPresent").and_then(Value::as_bool),
            agent: text("agent"),
            activity: PaneActivity::of_read(&reply).unwrap_or_else(|error| {
                tracing::error!(%error, %session_id, "a pane's activity could not be read");
                PaneActivity::Unknown
            }),
            conversation: text("conversationId"),
            prompt_open: entry.get("promptId").is_some_and(|id| !id.is_null())
                || entry
                    .get("pending")
                    .is_some_and(|pending| !pending.is_null()),
            // The pending card's id is `id` (ReferencePrompt), not `promptId`.
            prompt_id: text("promptId").or_else(|| prompt.as_ref().map(|open| open.id.clone())),
            prompt,
            compaction: None,
        }))
    }

    async fn hand_over(
        &self,
        session_id: &str,
        request_id: &str,
        text: &str,
        conversation: Option<&str>,
    ) -> ferryx_hub::supervisor::pane_host::Handover {
        self.pane_send(pane_send_request(
            session_id,
            request_id,
            text,
            conversation,
            ferryx_agent_control_proto::SendMode::AfterTurn,
        ))
        .await
    }

    async fn steer(
        &self,
        session_id: &str,
        request_id: &str,
        text: &str,
        conversation: Option<&str>,
    ) -> ferryx_hub::supervisor::pane_host::Handover {
        self.pane_send(steer_request(session_id, request_id, text, conversation))
            .await
    }

    async fn turn_result(
        &self,
        request_id: &str,
    ) -> Result<
        ferryx_hub::supervisor::pane_host::TurnOutcome,
        ferryx_hub::supervisor::pane_host::PaneError,
    > {
        use ferryx_hub::supervisor::pane_host::{PaneActivity, TurnOutcome};
        use ferryx_hub::supervisor::pane_host::{PaneError, PANE_HOST_FAILED};
        let reply = self
            .pane_control(AgentControlOp::TurnResult {
                request_id: request_id.to_owned(),
            })
            .await?;
        let event: ferryx_agent_control_proto::turn_result::TurnResultEvent =
            serde_json::from_value(reply.clone()).map_err(|error| {
                PaneError::new(
                    PANE_HOST_FAILED,
                    format!("the daemon's turn result could not be read ({error}): {reply}"),
                )
            })?;
        let outcome: TurnOutcome = serde_json::from_value(
            serde_json::to_value(&event.result)
                .map_err(|error| PaneError::new(PANE_HOST_FAILED, error.to_string()))?,
        )
        .map_err(|error| PaneError::new(PANE_HOST_FAILED, error.to_string()))?;
        // The daemon answers "unknown" for now while the agent is still at the turn (a busy
        // pane without a completion, a turn not attributed yet): that is still running. Only an
        // unknown of a pane that stopped working, or is gone, is final.
        let TurnOutcome::Unknown { reason } = &outcome else {
            return Ok(outcome);
        };
        if reason.as_deref() == Some(ferryx_agent_control::turn_result::BUSY_WITHOUT_COMPLETION) {
            return Ok(TurnOutcome::Running);
        }
        let Some(session_id) = event.session_id else {
            return Ok(outcome);
        };
        Ok(match self.read(&session_id).await? {
            Some(reading)
                if reading.agent_alive()
                    && matches!(
                        reading.activity,
                        PaneActivity::Working | PaneActivity::Blocked
                    ) =>
            {
                TurnOutcome::Running
            }
            _ => outcome,
        })
    }

    async fn later_answers(
        &self,
        request_id: &str,
    ) -> Result<
        Vec<ferryx_hub::supervisor::pane_host::LaterAnswer>,
        ferryx_hub::supervisor::pane_host::PaneError,
    > {
        use ferryx_hub::supervisor::pane_host::{PaneError, PANE_HOST_FAILED};
        let mut reply = self
            .pane_control(AgentControlOp::TurnResult {
                request_id: request_id.to_owned(),
            })
            .await?;
        // A daemon older than later answers names none.
        match reply.get_mut("laterAnswers").map(Value::take) {
            Some(later) => serde_json::from_value(later).map_err(|error| {
                PaneError::new(
                    PANE_HOST_FAILED,
                    format!("the daemon's later answers could not be read: {error}"),
                )
            }),
            None => Ok(Vec::new()),
        }
    }

    async fn wait_result(
        &self,
        session_id: &str,
        request_id: &str,
        timeout: std::time::Duration,
    ) -> Result<
        ferryx_hub::supervisor::pane_host::TurnOutcome,
        ferryx_hub::supervisor::pane_host::PaneError,
    > {
        use ferryx_hub::supervisor::pane_host::TurnOutcome;
        let deadline = tokio::time::Instant::now() + timeout;
        let (mut instance, mut after) = (None::<String>, 0_u64);
        loop {
            let outcome = self.turn_result(request_id).await?;
            if outcome.is_settled() {
                return Ok(outcome);
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(TurnOutcome::Running);
            }
            // The daemon answers once the pane's agent reports anything newer than `after`.
            let waited = self
                .pane_control(AgentControlOp::Wait {
                    session_id: session_id.to_owned(),
                    until: "any".to_owned(),
                    instance: instance.clone(),
                    after_revision: None,
                    after,
                    timeout_ms: u64::try_from(left.as_millis()).unwrap_or(u64::MAX).max(1),
                })
                .await;
            match waited {
                Ok(reply) => {
                    instance = reply
                        .get("instance")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    after = reply
                        .get("afterSequence")
                        .and_then(Value::as_u64)
                        .unwrap_or(after);
                }
                Err(error) if error.code == "TIMEOUT" => {}
                Err(error) => {
                    if !self.pane_listed(session_id).await? {
                        let outcome = self.turn_result(request_id).await?;
                        return Ok(if outcome.is_settled() {
                            outcome
                        } else {
                            TurnOutcome::PaneGone
                        });
                    }
                    return Err(error);
                }
            }
        }
    }

    async fn answer(
        &self,
        session_id: &str,
        prompt: &ferryx_hub::supervisor::pane_prompt::OpenPrompt,
        answer: Value,
        request_id: &str,
    ) -> Result<(), ferryx_hub::supervisor::pane_host::PaneError> {
        let answer = serde_json::from_value(answer).map_err(|error| {
            ferryx_hub::supervisor::pane_host::PaneError::new(
                ferryx_hub::supervisor::pane_host::PANE_HOST_FAILED,
                format!("a prompt answer has another shape: {error}"),
            )
        })?;
        self.pane_control(AgentControlOp::Answer {
            session_id: session_id.to_owned(),
            prompt_id: prompt.id.clone(),
            screen_revision: prompt.screen_revision.clone(),
            answer,
            request_id: Some(format!("{request_id}-answer")),
        })
        .await
        .map(drop)
    }

    async fn interrupt(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<(), ferryx_hub::supervisor::pane_host::PaneError> {
        self.pane_control(AgentControlOp::Stop {
            session_id: session_id.to_owned(),
            request_id: Some(format!("{request_id}-stop")),
        })
        .await
        .map(drop)
    }

    async fn close(
        &self,
        session_id: &str,
        how: ferryx_hub::supervisor::pane_host::PaneClose,
    ) -> Result<(), ferryx_hub::supervisor::pane_host::PaneError> {
        use ferryx_daemon_client::terminal::ClosePurpose;
        use ferryx_hub::supervisor::pane_host::{PaneClose, PaneError, PANE_HOST_FAILED};
        let purpose = match how {
            PaneClose::Done => ClosePurpose::Pane,
            PaneClose::Stop => ClosePurpose::Stop,
        };
        self.client
            .close_terminal_for(session_id, purpose)
            .await
            .map_err(|error| PaneError::new(PANE_HOST_FAILED, error.to_string()))?;
        // A login a pane for others refreshed in its last moments reaches the owner. Only such a
        // pane: any other close never waits on the owner's auth.json lock.
        let Some(home) = private_panes::closed(session_id) else {
            return Ok(());
        };
        let owner = ferryx_hub::meta::supervisor::agent_dir();
        let session_id = session_id.to_owned();
        let _ = ferryx_foundation::blocking::run_blocking(move || {
            super::agent_home::PrivateAgent::release(&home, &session_id);
            if let Some(owner) = owner {
                super::agent_login::sync_all(&owner);
            }
            Ok(())
        })
        .await;
        Ok(())
    }
}
