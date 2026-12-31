//! The daemon's paired-host side of a supervisor lane ([`ferryx_hub::paired_lane`]): every
//! step is answered by the target host itself through the transport the desktop already uses
//! for that host (paired operations, forwarded agent control, the `execV1` stream).
//!
//! - **Reachability** is the paired-host inventory's view: online, machine-paired, usable.
//! - **Readings** are the host's own resource sample (`resourceUsageV1`) and its live agent
//!   panes (forwarded agent-control list).
//! - **Worktree**: the host creates the lane's managed worktree in the project the owner
//!   registered on it for that checkout; a project the owner never registered there is refused.
//! - **Agent pane**: spawned on the host (`agentControlSpawnV1`) in that worktree. The trust
//!   dialog is answered only under the hub's rule for a hub-created worktree of a project the
//!   owner registered on that host ([`lane_launch::settle_new_pane`] over forwarded reads and
//!   answers); this machine's agent trust stores are never consulted for another host. A pinned
//!   model cannot be read back from another host, so such a pane is held for the owner.
//! - **Checks** run as programs without a shell (`execV1`) and file reads (`pairedFileReadV1`).
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::agent_control::{LaneLaunch, LaunchedAgent, PAIRED_HOST_CAPABILITY_UNAVAILABLE};
use ferryx_hub::paired_lane::{
    CommandRun, HostReach, HostRefusal, PairedLaneHost, RemoteWorktree, PAIRED_HOST_UNREACHABLE,
};
use ferryx_hub::supervisor::lane_admission::HostReadings;
use serde_json::Value;

use super::lane_launch::{self, LanePane, PaneView};
use super::DaemonBridge;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::paired_host::client::{ClientError, Operation, OperationRequest, OperationResult};
use crate::paired_host::inventory::{AuthStatus, GrantScope, HostView};
use crate::remote::machine_protocol as m;
use ferryx_agent_control_proto::AgentControlOp;

/// Most stdout (and, separately, stderr) a check keeps from a program run on a paired host.
const STDOUT_MAX_BYTES: usize = 1 << 20;

/// A page of a file read from a paired host.
const FILE_PAGE_BYTES: u64 = 512 * 1024;

/// The paired-host lane transport of this daemon.
pub struct PairedLanes(pub Arc<DaemonBridge>);

fn refusal(code: &str, message: impl Into<String>) -> HostRefusal {
    HostRefusal::new(code, message)
}

fn client_refusal(error: ClientError) -> HostRefusal {
    let message = error
        .machine_error
        .as_ref()
        .map(|machine| machine.message.clone())
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| error.code.clone());
    // The inventory's own word for a host it cannot reach now.
    let code = if error.code == "HOST_UNAVAILABLE" {
        PAIRED_HOST_UNREACHABLE.to_owned()
    } else {
        error.code
    };
    HostRefusal::new(code, message)
}

/// Why a listed host cannot be asked anything now, if it cannot.
fn unusable(host: &HostView) -> Option<String> {
    if let Some(reason) = &host.unavailable_reason {
        return Some(reason.clone());
    }
    if host.auth_status != AuthStatus::Paired {
        return Some("its pairing needs the owner's authorization".to_owned());
    }
    if host.grant_scope != GrantScope::Machine {
        return Some("it is paired without machine access".to_owned());
    }
    (!host.online).then(|| "it is offline".to_owned())
}

fn same_path(left: &str, right: &str) -> bool {
    let trim = |path: &str| path.trim_end_matches(['/', '\\']).replace('\\', "/");
    trim(left) == trim(right)
}

impl PairedLanes {
    /// The usable host `host_id`, or why it cannot be asked.
    async fn host(&self, host_id: &str) -> Result<HostView, HostRefusal> {
        let hosts = self
            .0
            .client
            .paired_host_list()
            .await
            .map_err(|error| refusal(&error.code, error.message))?;
        let host = hosts
            .into_iter()
            .find(|host| host.host_id == host_id)
            .ok_or_else(|| {
                refusal(
                    PAIRED_HOST_UNREACHABLE,
                    format!("{host_id} is not a paired host"),
                )
            })?;
        match unusable(&host) {
            Some(why) => Err(refusal(
                PAIRED_HOST_UNREACHABLE,
                format!("{host_id}: {why}"),
            )),
            None => Ok(host),
        }
    }

    async fn operation(
        &self,
        host: &HostView,
        operation: Operation,
    ) -> Result<OperationResult, HostRefusal> {
        self.0
            .client
            .paired_host_operation(OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation,
            })
            .await
            .map(|response| response.result)
            .map_err(client_refusal)
    }

    /// One agent-control request forwarded to `host`, stamped with the supervisor fence when it
    /// is input.
    async fn agent_control(
        &self,
        host: &str,
        request: AgentControlOp,
    ) -> Result<Value, HostRefusal> {
        let (supervisor_fence, supervisor_account, supervisor_id) =
            ferryx_agent_control_proto::fence::wire(
                crate::agent_control::fence::stamp_for(&request)
                    .map_err(|fence| refusal(fence.code(), fence.message()))?,
            );
        let response = self
            .0
            .client
            .send_request(DaemonRequest::AgentControl {
                request,
                host_id: Some(host.to_owned()),
                supervisor_fence,
                supervisor_account,
                supervisor_id,
            })
            .await
            .map_err(|error| refusal("AGENT_CONTROL_FAILED", error.to_string()))?;
        match response {
            DaemonResponse::AgentControlOk { result } => Ok(result),
            DaemonResponse::Error { code, message, .. } => {
                let code = match code.as_deref() {
                    Some("HOST_UNAVAILABLE") => PAIRED_HOST_UNREACHABLE.to_owned(),
                    Some(code) => code.to_owned(),
                    None => "AGENT_CONTROL_FAILED".to_owned(),
                };
                Err(HostRefusal::new(code, message))
            }
            _ => Err(refusal(
                "AGENT_CONTROL_FAILED",
                "the daemon gave an unexpected answer to a paired agent-control request",
            )),
        }
    }

    /// The host project registered for the checkout `repo`, by its host workspace id.
    async fn project_of(&self, host: &HostView, repo: &str) -> Result<String, HostRefusal> {
        let OperationResult::Projects(projects) = self.operation(host, Operation::Projects).await?
        else {
            return Err(refusal(
                "UNEXPECTED_RESULT",
                "the host answered projects with another result",
            ));
        };
        projects
            .projects
            .iter()
            .find(|project| {
                project.metadata.availability == m::Availability::Ready
                    && same_path(&project.metadata.repo_root, repo)
            })
            .map(|project| project.remote_workspace_id.clone())
            .ok_or_else(|| {
                refusal(
                    "PROJECT_NOT_REGISTERED",
                    format!(
                        "the owner has not registered {repo} as a project on {}",
                        host.host_id
                    ),
                )
            })
    }

    async fn capabilities(&self, host: &HostView) -> Result<Vec<String>, HostRefusal> {
        match self.operation(host, Operation::Capabilities).await? {
            OperationResult::Capabilities(capabilities) => Ok(capabilities.capabilities),
            _ => Err(refusal(
                "UNEXPECTED_RESULT",
                "the host answered capabilities with another result",
            )),
        }
    }

    /// Runs `argv` without a shell in `cwd` on `host` through its `execV1` stream.
    async fn exec(
        &self,
        host: &HostView,
        cwd: &str,
        argv: &[String],
        timeout: Duration,
    ) -> Result<CommandRun, HostRefusal> {
        use crate::remote::exec_api::{
            ExecClientControl, ExecServerControl, ExecStartRequest, EXEC_FRAME_STDERR,
            EXEC_FRAME_STDOUT,
        };
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let Some((program, args)) = argv.split_first() else {
            return Err(refusal("INVALID_REQUEST", "a check names no program"));
        };
        let service = self
            .0
            .gateway
            .as_ref()
            .and_then(|gateway| gateway.paired_hosts())
            .ok_or_else(|| {
                refusal(
                    PAIRED_HOST_CAPABILITY_UNAVAILABLE,
                    "this hub runs outside the daemon, so it cannot open a paired exec stream",
                )
            })?;
        let stream = crate::paired_host::client::MachineClient::new()
            .attach_exec(&service, host.host_id.clone(), host.generation)
            .await
            .map_err(client_refusal)?;
        let _lease = stream.lease;
        let (mut sink, mut source) = stream.socket.split();
        let start = ExecStartRequest {
            command: program.clone(),
            args: args.to_vec(),
            cwd: Some(cwd.to_owned()),
            workspace_id: None,
            env: BTreeMap::new(),
            close_stdin: true,
        };
        let start = serde_json::to_string(&start)
            .map_err(|error| refusal("INVALID_REQUEST", error.to_string()))?;
        sink.send(WsMessage::Text(start.into()))
            .await
            .map_err(|error| refusal("EXEC_STREAM_CLOSED", error.to_string()))?;
        let finished = async {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            while let Some(message) = source.next().await {
                match message {
                    Ok(WsMessage::Binary(bytes)) => {
                        if let Some((&channel, body)) = bytes.split_first() {
                            let kept = match channel {
                                EXEC_FRAME_STDOUT => Some(&mut stdout),
                                EXEC_FRAME_STDERR => Some(&mut stderr),
                                _ => None,
                            };
                            if let Some(kept) = kept.filter(|kept| kept.len() < STDOUT_MAX_BYTES) {
                                let room = STDOUT_MAX_BYTES - kept.len();
                                kept.extend_from_slice(&body[..body.len().min(room)]);
                            }
                        }
                    }
                    Ok(WsMessage::Text(text)) => {
                        match serde_json::from_str::<ExecServerControl>(&text) {
                            Ok(ExecServerControl::Exit { exit_code, .. }) => {
                                return Ok(CommandRun {
                                    exit_code,
                                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                                });
                            }
                            Ok(ExecServerControl::Error { code, message }) => {
                                return Err(HostRefusal::new(code, message));
                            }
                            Err(_) => {}
                        }
                    }
                    Ok(WsMessage::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            Err(refusal(
                "EXEC_STREAM_CLOSED",
                "the host closed the exec stream before the program ended",
            ))
        };
        match tokio::time::timeout(timeout, finished).await {
            Ok(result) => result,
            Err(_) => {
                let kill = ExecClientControl::Signal {
                    signal: "KILL".to_owned(),
                };
                if let Ok(kill) = serde_json::to_string(&kill) {
                    let _ = sink.send(WsMessage::Text(kill.into())).await;
                }
                Err(refusal(
                    "TIMED_OUT",
                    format!(
                        "{program} did not end within {}s on {}",
                        timeout.as_secs(),
                        host.host_id
                    ),
                ))
            }
        }
    }
}

#[async_trait]
impl PairedLaneHost for PairedLanes {
    async fn resolve_host(&self, name: &str) -> Result<Option<String>, HostRefusal> {
        let name = name.trim();
        if name == ferryx_hub::agent_control::LOCAL_HOST_ID {
            return Ok(None);
        }
        // This machine is never in its own paired list: it answers to its machine id and the
        // name it enrolled with (the identity's display name unless the owner chose another).
        let this = ferryx_foundation::blocking::run_blocking(|| {
            Ok(crate::remote::auth::canonical_identity_dir()
                .ok()
                .and_then(|dir| crate::remote::auth::load_or_generate_machine_identity(&dir).ok()))
        })
        .await
        .ok()
        .flatten();
        if this.is_some_and(|this| {
            this.machine_id == name || this.display_name.eq_ignore_ascii_case(name)
        }) {
            return Ok(None);
        }
        let hosts = self
            .0
            .client
            .paired_host_list()
            .await
            .map_err(|error| refusal(&error.code, error.message))?;
        let named: Vec<HostView> = hosts
            .into_iter()
            .filter(|host| {
                host.host_id == name
                    || host.machine_id == name
                    || host.display_label.eq_ignore_ascii_case(name)
            })
            .collect();
        match named.as_slice() {
            [] => Err(refusal(
                PAIRED_HOST_UNREACHABLE,
                format!("no paired host is named {name}"),
            )),
            [host] => match unusable(host) {
                Some(why) => Err(refusal(PAIRED_HOST_UNREACHABLE, format!("{name}: {why}"))),
                None => Ok(Some(host.host_id.clone())),
            },
            _ => Err(refusal(
                "AMBIGUOUS_HOST",
                format!(
                    "{} paired hosts are named {name}; name one by its machine id",
                    named.len()
                ),
            )),
        }
    }
    async fn reach(&self, host_id: &str) -> HostReach {
        match self.host(host_id).await {
            Ok(_) => HostReach::Reachable,
            Err(refused) if refused.code == PAIRED_HOST_UNREACHABLE => {
                HostReach::Unreachable(refused.message)
            }
            Err(refused) => HostReach::Unknown(refused.to_string()),
        }
    }

    async fn readings(&self, host_id: &str, _cwd: &str) -> Result<HostReadings, HostRefusal> {
        let host = self.host(host_id).await?;
        let OperationResult::Resources(sample) =
            self.operation(&host, Operation::Resources).await?
        else {
            return Err(refusal(
                "UNEXPECTED_RESULT",
                "the host answered resources with another result",
            ));
        };
        Ok(HostReadings {
            disk_free_bytes: sample.disk_free_bytes,
            memory_total_bytes: sample.memory_total_bytes,
            memory_available_bytes: sample
                .memory_total_bytes
                .zip(sample.memory_used_bytes)
                .map(|(total, used)| total.saturating_sub(used)),
        })
    }

    async fn create_worktree(
        &self,
        host_id: &str,
        checkout: &str,
        lane_key: &str,
    ) -> Result<RemoteWorktree, HostRefusal> {
        let host = self.host(host_id).await?;
        let workspace_id = self.project_of(&host, checkout).await?;
        let identity = m::WorktreeIdentity {
            ws_id: workspace_id.clone(),
            slug: format!("lane-{lane_key}"),
        };
        let created = self
            .operation(
                &host,
                Operation::CreateWorktree {
                    request: m::CreateWorktreeRequest {
                        request_id: uuid::Uuid::new_v4().to_string(),
                        workspace_id: workspace_id.clone(),
                        worktree: identity.clone(),
                        base_ref: None,
                    },
                },
            )
            .await;
        let tree = match created {
            Ok(OperationResult::CreateWorktree(tree)) => tree,
            Ok(_) => {
                return Err(refusal(
                    "UNEXPECTED_RESULT",
                    "the host answered create worktree with another result",
                ))
            }
            // A lane relaunched after a failed start finds the worktree it already has.
            Err(refused) if refused.code == "WORKTREE_EXISTS" => {
                let OperationResult::Worktrees(listed) = self
                    .operation(
                        &host,
                        Operation::Worktrees {
                            workspace_id: workspace_id.clone(),
                        },
                    )
                    .await?
                else {
                    return Err(refusal(
                        "UNEXPECTED_RESULT",
                        "the host answered worktrees with another result",
                    ));
                };
                listed
                    .worktrees
                    .into_iter()
                    .find(|tree| tree.identity.as_ref() == Some(&identity))
                    .ok_or(refused)?
            }
            Err(refused) => return Err(refused),
        };
        Ok(RemoteWorktree {
            path: tree.path,
            repo: checkout.to_owned(),
            branch: tree.branch,
            head: Some(tree.head).filter(|head| !head.is_empty()),
        })
    }

    async fn launch_agent_pane(
        &self,
        host_id: &str,
        cwd: &str,
        lane: &LaneLaunch,
    ) -> Result<LaunchedAgent, HostRefusal> {
        use ferryx_hub::agent_control::{AGENT_LAUNCH_UNAVAILABLE, LANE_MODEL_UNVERIFIED};
        let host = self.host(host_id).await?;
        let capabilities = self.capabilities(&host).await?;
        if !capabilities.iter().any(|capability| {
            capability == ferryx_agent_control_proto::AGENT_CONTROL_SPAWN_CAPABILITY
        }) {
            return Err(refusal(
                PAIRED_HOST_CAPABILITY_UNAVAILABLE,
                format!(
                    "{host_id} cannot open an agent pane ({})",
                    ferryx_agent_control_proto::AGENT_CONTROL_SPAWN_CAPABILITY
                ),
            ));
        }
        let repo = lane
            .owned_worktree
            .as_ref()
            .map_or(cwd, |tree| tree.repo.as_str());
        let workspace_id = self.project_of(&host, repo).await?;
        // The owner's configured agent is never replaced; otherwise the first one the host has.
        let configured = ferryx_hub::hub_env::var("FERRYX_HUB_LANE_AGENT")
            .ok()
            .map(|agent| agent.trim().to_owned())
            .filter(|agent| !agent.is_empty());
        let candidates: Vec<String> = match &configured {
            Some(agent) => vec![agent.clone()],
            None => super::LANE_AGENT_ORDER
                .iter()
                .map(|agent| (*agent).to_owned())
                .collect(),
        };
        let mut last = None;
        for agent in candidates {
            let args = match &lane.model {
                None => Vec::new(),
                Some(model) => match ferryx_hub::supervisor::lane_launch::model_args(&agent, model)
                {
                    Some(args) => args,
                    None => {
                        last = Some(refusal(
                            LANE_MODEL_UNVERIFIED,
                            format!("{agent} cannot be started on the pinned lane model {model}"),
                        ));
                        continue;
                    }
                },
            };
            let spawned = self
                .agent_control(
                    host_id,
                    AgentControlOp::Spawn {
                        agent: agent.clone(),
                        cwd: cwd.to_owned(),
                        workspace_id: Some(workspace_id.clone()),
                        parent_session_id: None,
                        name: None,
                        prompt: None,
                        command: None,
                        args,
                        request_id: super::hub_spawn_request_id(),
                        profile: None,
                    },
                )
                .await;
            let result = match spawned {
                Ok(result) => result,
                Err(refused)
                    if configured.is_none()
                        && refused.code == ferryx_agent_control_proto::AGENT_NOT_INSTALLED_CODE =>
                {
                    last = Some(refused);
                    continue;
                }
                Err(refused) => return Err(refused),
            };
            let session_id = result
                .pointer("/session/sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| refusal("LAUNCH_FAILED", "the host's agent spawn named no session"))?
                .to_owned();
            let hold = self
                .settle(host_id, &agent, &session_id, cwd, lane)
                .await
                .err();
            return Ok(LaunchedAgent {
                agent,
                session_id,
                hold,
            });
        }
        Err(last.unwrap_or_else(|| {
            refusal(
                AGENT_LAUNCH_UNAVAILABLE,
                format!(
                    "no coding agent of {} is installed on {host_id}",
                    super::LANE_AGENT_ORDER.join(", ")
                ),
            )
        }))
    }

    async fn supports_child_result_reporting(&self, host_id: &str) -> Result<bool, HostRefusal> {
        let host = self.host(host_id).await?;
        let capabilities = self.capabilities(&host).await?;
        Ok(ferryx_agent_control_proto::capability_advertised(
            &capabilities,
            ferryx_agent_control_proto::AGENT_CONTROL_CHILD_RESULT_CAPABILITY,
        ))
    }

    async fn check_capability(&self, host_id: &str) -> Result<(), HostRefusal> {
        let host = self.host(host_id).await?;
        let capabilities = self.capabilities(&host).await?;
        let missing: Vec<&str> = [
            crate::remote::exec_api::EXEC_CAPABILITY,
            crate::paired_host::file_read::PAIRED_FILE_READ_CAPABILITY,
        ]
        .into_iter()
        .filter(|wanted| !capabilities.iter().any(|capability| capability == wanted))
        .collect();
        if !missing.is_empty() {
            return Err(refusal(
                PAIRED_HOST_CAPABILITY_UNAVAILABLE,
                format!(
                    "{host_id} cannot run checks: it lacks {}",
                    missing.join(", ")
                ),
            ));
        }
        if self
            .0
            .gateway
            .as_ref()
            .and_then(|gateway| gateway.paired_hosts())
            .is_none()
        {
            return Err(refusal(
                PAIRED_HOST_CAPABILITY_UNAVAILABLE,
                "this hub runs outside the daemon, so it cannot run checks on a paired host",
            ));
        }
        Ok(())
    }

    async fn run_command(
        &self,
        host_id: &str,
        cwd: &str,
        argv: &[String],
        timeout: Duration,
    ) -> Result<CommandRun, HostRefusal> {
        let host = self.host(host_id).await?;
        self.exec(&host, cwd, argv, timeout).await
    }

    async fn read_file(
        &self,
        host_id: &str,
        cwd: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, HostRefusal> {
        use base64::Engine;
        let host = self.host(host_id).await?;
        let mut bytes = Vec::new();
        loop {
            let read = self
                .operation(
                    &host,
                    Operation::FileRead {
                        request: m::FileReadRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            session_id: None,
                            cwd: Some(cwd.to_owned()),
                            path: path.to_owned(),
                            offset: bytes.len() as u64,
                            length: FILE_PAGE_BYTES as u32,
                            copy: false,
                            stream: false,
                        },
                    },
                )
                .await?;
            let OperationResult::FileRead(page) = read else {
                return Err(refusal(
                    "UNEXPECTED_RESULT",
                    "the host answered a file read with another result",
                ));
            };
            if page.total_bytes > max_bytes {
                return Err(refusal(
                    "FILE_TOO_LARGE",
                    format!(
                        "{path} is {} bytes, more than a check reads ({max_bytes})",
                        page.total_bytes
                    ),
                ));
            }
            let data = base64::engine::general_purpose::STANDARD
                .decode(page.data)
                .map_err(|error| refusal("UNEXPECTED_RESULT", error.to_string()))?;
            let empty = data.is_empty();
            bytes.extend_from_slice(&data);
            if page.eof || empty || bytes.len() as u64 >= page.total_bytes {
                return Ok(bytes);
            }
        }
    }
}

impl PairedLanes {
    /// [`lane_launch::settle_new_pane`] for a pane on `host`, read and answered on that host.
    /// Only the hub's rule decides the trust dialog: whether the owner registered the project on
    /// that host; this machine's agent trust stores say nothing about another host. A pinned
    /// model cannot be read back from another host, so the pane is held for the owner.
    async fn settle(
        &self,
        host: &str,
        agent: &str,
        session_id: &str,
        cwd: &str,
        lane: &LaneLaunch,
    ) -> Result<(), String> {
        let pane = HostPane {
            lanes: self,
            host,
            revision: Mutex::new(None),
        };
        let without_model = LaneLaunch {
            model: None,
            ..lane.clone()
        };
        lane_launch::settle_new_pane(&pane, agent, session_id, cwd, &without_model, false).await?;
        match &lane.model {
            Some(model) => Err(format!(
                "{}: {agent} was started on {host} with the pinned lane model {model}, but a paired host does not report a pane's model to this hub, so it is unconfirmed",
                ferryx_hub::agent_control::LANE_MODEL_UNVERIFIED
            )),
            None => Ok(()),
        }
    }
}

/// A new lane pane on a paired host, read, awaited and answered through forwarded agent control.
struct HostPane<'a> {
    lanes: &'a PairedLanes,
    host: &'a str,
    /// The screen revision of the last read, so a wait returns on the next one.
    revision: Mutex<Option<String>>,
}

#[async_trait]
impl LanePane for HostPane<'_> {
    async fn view(&self, session_id: &str) -> Result<PaneView, String> {
        let read = self
            .lanes
            .agent_control(
                self.host,
                AgentControlOp::Read {
                    session_id: session_id.to_owned(),
                },
            )
            .await
            .map_err(|refused| refused.to_string())?;
        let view = lane_launch::pane_view(&read);
        *self
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = view.revision.clone();
        Ok(view)
    }

    async fn changed(&self, session_id: &str, wait: Duration) {
        let after_revision = self
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let bounded = wait.min(lane_launch::LOOK_INTERVAL * 10);
        let waited = self
            .lanes
            .agent_control(
                self.host,
                AgentControlOp::Wait {
                    session_id: session_id.to_owned(),
                    until: "any".to_owned(),
                    instance: None,
                    after_revision,
                    after: 0,
                    timeout_ms: u64::try_from(bounded.as_millis()).unwrap_or(u64::MAX),
                },
            )
            .await;
        if waited.is_err() {
            // A host that cannot wait is looked at again after a bounded pause.
            tokio::time::sleep(wait.min(lane_launch::LOOK_INTERVAL)).await;
        }
    }

    async fn answer(
        &self,
        session_id: &str,
        prompt_id: &str,
        revision: &str,
        option: u32,
    ) -> Result<(), String> {
        self.lanes
            .agent_control(
                self.host,
                AgentControlOp::Answer {
                    session_id: session_id.to_owned(),
                    prompt_id: prompt_id.to_owned(),
                    screen_revision: revision.to_owned(),
                    answer: crate::remote::reference_chat::types::ReferencePromptAnswer {
                        option_index: Some(option),
                        ..Default::default()
                    },
                    request_id: Some(format!(
                        "{}lane-trust-{}",
                        ferryx_hub::supervisor::adapters::SUPERVISOR_REQUEST_PREFIX,
                        uuid::Uuid::new_v4().simple()
                    )),
                },
            )
            .await
            .map(|_| ())
            .map_err(|refused| refused.to_string())
    }

    fn reported_model(&self, _session_id: &str) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scoped_contracts::Epoch;

    fn view(online: bool, auth: AuthStatus, scope: GrantScope, reason: Option<&str>) -> HostView {
        HostView {
            host_id: "far".into(),
            relay_origin: "https://relay.example".into(),
            machine_id: "m-1".into(),
            display_label: "far".into(),
            grant_scope: scope,
            generation: Epoch(1),
            auth_status: auth,
            online,
            ssh_host_id: None,
            device_id: None,
            unavailable_reason: reason.map(str::to_owned),
            published_origins: Vec::new(),
        }
    }

    #[test]
    fn only_an_online_machine_paired_usable_host_is_asked() {
        assert_eq!(
            unusable(&view(true, AuthStatus::Paired, GrantScope::Machine, None)),
            None
        );
        assert!(
            unusable(&view(false, AuthStatus::Paired, GrantScope::Machine, None))
                .unwrap()
                .contains("offline")
        );
        assert!(unusable(&view(
            true,
            AuthStatus::Paired,
            GrantScope::Machine,
            Some("revoked")
        ))
        .unwrap()
        .contains("revoked"));
        assert!(unusable(&view(true, AuthStatus::Paired, GrantScope::Mirror, None)).is_some());
        assert!(unusable(&view(
            true,
            AuthStatus::NeedsMachineGrant,
            GrantScope::Machine,
            None
        ))
        .is_some());
    }

    #[test]
    fn a_host_checkout_matches_across_separators_and_trailing_slashes() {
        assert!(same_path("/srv/app", "/srv/app/"));
        assert!(same_path(r"C:\code\app", "C:/code/app"));
        assert!(!same_path("/srv/app", "/srv/app2"));
    }

    #[test]
    fn an_unavailable_host_error_is_the_unreachable_code() {
        let error = ClientError {
            code: "HOST_UNAVAILABLE".into(),
            machine_error: None,
            request_id: None,
            ambiguous: false,
        };
        assert_eq!(client_refusal(error).code, PAIRED_HOST_UNREACHABLE);
        let refused = client_refusal(ClientError {
            code: "UNSUPPORTED".into(),
            machine_error: None,
            request_id: None,
            ambiguous: false,
        });
        assert_eq!(refused.code, "UNSUPPORTED");
    }
}
