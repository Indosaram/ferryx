//! A standby desktop's supervisor calls, answered by the lease holder over the paired channel
//! (`supervisor/peer/*`, served by todo 1's holder routes). The closed forwarding table is
//! [`respond`]: the snapshot, panel, PR lane, conversation, memory and transcript reads,
//! converse, every panel control, and agent control of a pane only the holder reaches. Fleet and
//! Role reads stay local; lane lifecycle and supervisor requests forward on their own paths.
//!
//! Nothing here runs on the holder or an unleased daemon ([`current_holder`] is `None`), and
//! nothing opens the local hub database: the call goes out before any hub entry point. Each
//! call is sent once through [`holder_link::HolderLink::forward`], whose single grant repair is
//! the only retry; a lost answer is reported, never sent again.
use super::holder_link::{AccountGrants, Holder, HolderLink, HolderSeen, PairedHosts};
use super::holder_refs::HolderNames;
use super::*;
use crate::daemon::protocol::{SupervisorDispatchAction, SupervisorReadAction};
use crate::paired_host::client::Operation;
use crate::remote::server::supervisor_api::peer::SupervisorPeerControl;
use ferryx_hub::supervisor::request::RequestFailure;

/// The link, holder, inventory and account grants one forwarded call goes through.
pub struct HolderRoute<'a> {
    pub link: &'a HolderLink,
    pub holder: &'a Holder,
    pub hosts: &'a dyn PairedHosts,
    pub account: &'a dyn AccountGrants,
}

/// The holder's answer to a request from this machine's owner, when this daemon is on standby
/// and the request is in the forwarding table; `None` runs it here as before. A process inside
/// a pane (`pane_peer`) does not act through the holder's supervisor routes, which cannot tell
/// it from the owner: its pause gets this daemon's standby refusal, and its agent control keeps
/// the paired agent-control path the holder's agent-control switch gates.
///
/// The future is boxed here, not at the call site: the daemon's request loop awaits it for
/// every local request, and in an unoptimized build `Box::pin(f())` there still builds `f`'s
/// whole future in that loop's poll frame (see `cli::DAEMON_WORKER_STACK_BYTES`) before moving
/// it to the heap.
pub fn holder_response<'a>(
    state: &'a Arc<RemoteGatewayState>,
    request: &'a DaemonRequest,
    pane_peer: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<DaemonResponse>> + Send + 'a>> {
    Box::pin(async move {
        let holder = current_holder()?;
        let hosts: Box<dyn PairedHosts> = match request {
            DaemonRequest::SupervisorChatV1 { .. } => holder_link::chat_hosts(),
            _ => Box::new(holder_link::DaemonPairedHosts(DaemonClient::new())),
        };
        let route = HolderRoute {
            link: &holder_link::LINK,
            holder: &holder,
            hosts: hosts.as_ref(),
            account: &holder_link::AccountService,
        };
        holder_response_via(&route, state, request, pane_peer).await
    })
}

/// [`holder_response`] on a standby whose holder link is `route`.
pub async fn holder_response_via(
    route: &HolderRoute<'_>,
    state: &Arc<RemoteGatewayState>,
    request: &DaemonRequest,
    pane_peer: bool,
) -> Option<DaemonResponse> {
    if pane_peer
        && matches!(
            request,
            DaemonRequest::SupervisorSetPaused { .. } | DaemonRequest::AgentControl { .. }
        )
    {
        return None;
    }
    // An inbox answer or cancel names its ask, never a pane: an ask this machine's own inbox holds
    // is answered here, and any other is one the holder's panel showed, so it goes to the holder.
    if let Some(ask_id) = inbox_ask_of(request) {
        if crate::remote::server::agent_control_service::inbox_holds_ask(state, ask_id).await {
            return None;
        }
    }
    if matches!(request, DaemonRequest::SupervisorSnapshot { .. }) {
        let local = supervisor_snapshot(state).await;
        return Some(DaemonResponse::SupervisorSnapshotOk {
            snapshot: holder_snapshot(route, local).await,
        });
    }
    respond(route, request).await
}

use crate::remote::server::agent_control_service::is_recovery_card_answer;

/// The ask an owner's inbox answer or cancel names, when it carries no host and no fence.
fn inbox_ask_of(request: &DaemonRequest) -> Option<&str> {
    match request {
        DaemonRequest::AgentControl {
            request:
                AgentControlOp::InboxAnswer(ferryx_agent_control_proto::InboxAnswerPayload {
                    ask_id,
                    ..
                })
                | AgentControlOp::InboxCancel(ferryx_agent_control_proto::InboxCancelPayload {
                    ask_id,
                    ..
                }),
            host_id: None,
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        } => Some(ask_id.as_str()),
        _ => None,
    }
}

/// The fields of the desktop snapshot's `hub` that describe the holder's own hub. For a bot this
/// machine does not host, nothing local describes it.
const FOREIGN_HUB_FIELDS: [&str; 8] = [
    "available",
    "running",
    "error",
    "takeoverProblem",
    "chatProblems",
    "telegram",
    "unreachableHosts",
    "machinesWithoutLease",
];

/// [`holder_response_via`] for a bot this machine does not host, reached on `route`'s holder:
/// nothing of this machine's own bot is in the answer, and nothing is queued here. `None`: the
/// request is not one the holder answers for this machine.
pub async fn foreign_response(
    route: &HolderRoute<'_>,
    state: &Arc<RemoteGatewayState>,
    request: &DaemonRequest,
) -> Option<DaemonResponse> {
    use ferryx_hub::supervisor_chat::ops::ChatOp;
    match request {
        DaemonRequest::SupervisorSnapshot { .. } => Some(DaemonResponse::SupervisorSnapshotOk {
            snapshot: foreign_snapshot(route).await,
        }),
        // The outbox is each machine's own, and this machine queues nothing for the bot.
        DaemonRequest::SupervisorChatV1 {
            op: ChatOp::OutboxList {},
            ..
        } => Some(DaemonResponse::SupervisorChatOk {
            value: json!({ "entries": [] }),
        }),
        DaemonRequest::SupervisorChatV1 {
            op: ChatOp::OutboxDiscard { .. },
            ..
        } => None,
        // The bot's pane operations go to its machine even when this one reaches the pane too:
        // the holder runs them under the machine-to-machine rule. A recovery card has no pane.
        DaemonRequest::AgentControl {
            request: operation,
            host_id,
            supervisor_fence: None,
            supervisor_account: None,
            ..
        } if host_id.is_some() || is_recovery_card_answer(operation) => {
            let call = HolderCall::Control(SupervisorPeerControl::Team {
                host_id: host_id
                    .clone()
                    .filter(|_| !is_recovery_card_answer(operation)),
                operation: operation.clone(),
            });
            Some(match forward(route, call).await {
                Ok(result) => DaemonResponse::AgentControlOk { result },
                Err(failure) => DaemonResponse::Error {
                    message: failure.message.clone(),
                    code: Some(failure.code.clone()),
                    details: Some(failure.to_json()),
                },
            })
        }
        DaemonRequest::SupervisorChatV1 { op, .. } => {
            Some(match forward(route, HolderCall::Chat(op.clone())).await {
                Ok(value) => DaemonResponse::SupervisorChatOk { value },
                Err(failure) => DaemonResponse::Error {
                    message: failure.message.clone(),
                    code: Some(failure.code.clone()),
                    details: Some(failure.to_json()),
                },
            })
        }
        _ => holder_response_via(route, state, request, false).await,
    }
}

/// The desktop snapshot of a bot another machine holds, in the shape a standby's has: the holder's
/// lanes and hub state, and in `hub.holderView` when it was last reached and why it was not now.
async fn foreign_snapshot(route: &HolderRoute<'_>) -> Value {
    let local = json!({
        "lanes": [],
        "watched": [],
        "actions": [],
        "supervisor": null,
        "hub": {
            "available": true,
            "running": true,
            "role": "standby",
            "holderMachineId": route.holder.machine_id,
            "holderLabel": route.holder.label,
            "holderPairing": "paired",
        },
    });
    let mut view = holder_snapshot(route, local).await;
    if let (Some(seen), Some(hub)) = (
        route.link.seen_from(route.holder),
        view.get_mut("hub").and_then(Value::as_object_mut),
    ) {
        for key in FOREIGN_HUB_FIELDS {
            if let Some(value) = seen.snapshot["hub"].get(key) {
                hub.insert(key.into(), value.clone());
            }
        }
    }
    view
}

/// Whether this daemon is on standby (a lease holder other than itself is named).
pub fn on_standby() -> bool {
    current_holder().is_some()
}

/// A holder answer without the field the desktop's reply needs: reported, never defaulted.
fn undecodable(field: &str) -> DaemonResponse {
    let failure = RequestFailure::new(
        "INTERNAL",
        format!("the supervisor holder's answer has no {field}"),
    );
    DaemonResponse::Error {
        message: failure.message.clone(),
        code: Some(failure.code.clone()),
        details: Some(failure.to_json()),
    }
}

/// One forwarded call before it is put in the holder's names.
#[derive(Debug, Clone)]
pub enum HolderCall {
    Read(SupervisorReadAction),
    Converse {
        text: String,
        mentions: Vec<String>,
        request_id: String,
        question_id: Option<String>,
    },
    Control(SupervisorPeerControl),
    /// One supervisor chat op for the holder's hub (`supervisor/peer/chat`); the holder runs it
    /// as this machine (`ChatCaller::PeerMachine`). Sent by `chat_dispatch` and `chat_outbox`.
    Chat(ferryx_hub::supervisor_chat::ops::ChatOp),
    /// One synced-memory exchange round (`supervisor/peer/memory-sync`), sent by `memory_sync`.
    MemorySync(ferryx_hub::sync::MemoryExchangeRequest),
}

/// The forwarding table: the call a desktop request becomes on a standby and the daemon answer
/// its result is, or `None` for a request this daemon serves itself. An inbox answer or cancel
/// without a host is in the table: [`holder_response_via`] has already kept one whose ask this
/// machine holds.
pub async fn respond(route: &HolderRoute<'_>, request: &DaemonRequest) -> Option<DaemonResponse> {
    use DaemonRequest as R;
    use SupervisorPeerControl as C;
    // A read of a pane (list, read, wait, events) an older holder cannot serve on its supervisor
    // routes still goes the paired agent-control path; a mutation is reported, never re-sent.
    let pane_read = matches!(
        request,
        R::AgentControl {
            request: AgentControlOp::List
                | AgentControlOp::Read { .. }
                | AgentControlOp::Wait { .. }
                | AgentControlOp::WaitMulti { .. }
                | AgentControlOp::TurnResult { .. }
                | AgentControlOp::Events { .. },
            ..
        }
    );
    let (call, answer): (HolderCall, fn(Value) -> DaemonResponse) = match request {
        R::SupervisorReadV1 {
            request: SupervisorReadAction::Fleet | SupervisorReadAction::Role,
            ..
        } => return None,
        R::SupervisorReadV1 { request, .. } => (HolderCall::Read(request.clone()), |value| {
            DaemonResponse::SupervisorReadV1Ok { value }
        }),
        R::SupervisorConverseV1 {
            text,
            mentions,
            request_id,
            question_id,
            ..
        } => (
            HolderCall::Converse {
                text: text.clone(),
                mentions: mentions.clone(),
                request_id: request_id.clone(),
                question_id: question_id.clone(),
            },
            |value| DaemonResponse::SupervisorConverseV1Ok { value },
        ),
        R::SupervisorSetPaused {
            lane_key, paused, ..
        } => (
            HolderCall::Control(C::SetPaused {
                lane_key: lane_key.clone(),
                paused: *paused,
            }),
            |value| match value["paused"].as_bool() {
                Some(paused) => DaemonResponse::SupervisorSetPausedOk { paused },
                None => undecodable("paused"),
            },
        ),
        R::SupervisorGlobalPause { paused, .. } => (
            HolderCall::Control(C::GlobalPause { paused: *paused }),
            |result| DaemonResponse::SupervisorControlOk { result },
        ),
        R::SupervisorGoal { request, .. } => (
            HolderCall::Control(C::Goal {
                request: request.clone(),
            }),
            |snapshot| DaemonResponse::SupervisorGoalOk { snapshot },
        ),
        R::SupervisorHandOver {
            host_id,
            session_id,
            instruction,
            ..
        } => (
            HolderCall::Control(C::HandOver {
                host_id: host_id.clone(),
                session_id: session_id.clone(),
                instruction: instruction.clone(),
            }),
            |value| match value["goalId"].as_str() {
                Some(goal_id) => DaemonResponse::SupervisorHandOverOk {
                    goal_id: goal_id.to_owned(),
                },
                None => undecodable("goalId"),
            },
        ),
        R::SupervisorActionUndo { id, .. } => {
            (HolderCall::Control(C::Undo { id: *id }), |result| {
                DaemonResponse::SupervisorControlOk { result }
            })
        }
        R::SupervisorSetup { request, .. } => (
            HolderCall::Control(C::Setup {
                request: request.clone(),
            }),
            |value| DaemonResponse::SupervisorSetupOk { value },
        ),
        R::SupervisorSettings { enabled, .. } => (
            HolderCall::Control(C::Settings { enabled: *enabled }),
            |result| DaemonResponse::SupervisorControlOk { result },
        ),
        R::SupervisorEngine { request, .. } => (
            HolderCall::Control(C::Engine {
                request: request.clone(),
            }),
            |snapshot| DaemonResponse::SupervisorEngineOk { snapshot },
        ),
        R::SupervisorDispatch { request, .. } => (
            HolderCall::Control(C::Dispatch {
                request: request.clone(),
            }),
            |result| DaemonResponse::SupervisorDispatchOk { result },
        ),
        // A recovery card lives in the holder's scheduler, wherever its pane is.
        R::AgentControl {
            request: operation,
            supervisor_fence: None,
            supervisor_account: None,
            ..
        } if is_recovery_card_answer(operation) => (
            HolderCall::Control(C::Team {
                host_id: None,
                operation: operation.clone(),
            }),
            |result| DaemonResponse::AgentControlOk { result },
        ),
        // The owner's own answer, stop or other pane operation (never a fenced supervisor
        // request) for a pane on the holder, or on a machine only the holder has paired.
        R::AgentControl {
            request,
            host_id: Some(host_id),
            supervisor_fence: None,
            supervisor_account: None,
            ..
        } => {
            if reached_directly(route, host_id).await {
                return None;
            }
            (
                HolderCall::Control(C::Team {
                    host_id: Some(host_id.clone()),
                    operation: request.clone(),
                }),
                |result| DaemonResponse::AgentControlOk { result },
            )
        }
        // The owner's answer or cancel of an ask this machine's inbox does not hold: the holder's.
        R::AgentControl {
            request: operation @ (AgentControlOp::InboxAnswer(_) | AgentControlOp::InboxCancel(_)),
            host_id: None,
            supervisor_fence: None,
            supervisor_account: None,
            ..
        } => (
            HolderCall::Control(C::Team {
                host_id: None,
                operation: operation.clone(),
            }),
            |result| DaemonResponse::AgentControlOk { result },
        ),
        _ => return None,
    };
    Some(match forward(route, call).await {
        Ok(value) => answer(value),
        Err(failure)
            if pane_read && failure.code == ferryx_hub::holder::SUPERVISOR_HOLDER_OUTDATED =>
        {
            return None
        }
        Err(failure) => DaemonResponse::Error {
            message: failure.message.clone(),
            code: Some(failure.code.clone()),
            details: Some(failure.to_json()),
        },
    })
}

/// Whether `host_id` is one of this machine's own paired hosts other than the holder: its
/// panes are controlled from here as before. An unreadable inventory keeps today's path.
async fn reached_directly(route: &HolderRoute<'_>, host_id: &str) -> bool {
    let Ok(own) = route.hosts.list().await else {
        return true;
    };
    own.iter()
        .find(|host| host.host_id == host_id)
        .is_some_and(|host| route.holder.machine_id.as_deref() != Some(host.machine_id.as_str()))
}

/// Sends one call to the holder in its names and answers in this machine's. The names come
/// from the last snapshot read of this holder, or one snapshot read first.
pub async fn forward(route: &HolderRoute<'_>, call: HolderCall) -> Result<Value, RequestFailure> {
    let read_snapshot = matches!(call, HolderCall::Read(SupervisorReadAction::Snapshot));
    let stops_a_turn = matches!(
        call,
        HolderCall::Chat(ferryx_hub::supervisor_chat::ops::ChatOp::CancelTurn { .. })
    );
    let resumes_a_stream = matches!(
        call,
        HolderCall::Chat(ferryx_hub::supervisor_chat::ops::ChatOp::ResumeStream { .. })
    );
    let seen = match route.link.seen_from(route.holder) {
        Some(seen) if !read_snapshot => seen,
        _ => {
            let seen = read_holder_snapshot(route).await?;
            if read_snapshot {
                return Ok(seen.snapshot);
            }
            seen
        }
    };
    let operation = holder_operation(&seen.names, call)?;
    let mut value = route
        .link
        .forward(route.holder, route.hosts, route.account, operation)
        .await
        .map_err(|failure| {
            if stops_a_turn && failure.code == "INVALID_REQUEST" {
                stop_unsupported(route.holder)
            } else if resumes_a_stream && failure.code == "INVALID_REQUEST" {
                // Older holder predates `resumeStream` and answers 400 INVALID_REQUEST: preserve
                // `INVALID_REQUEST` (status 400) cleanly so UI clients silently fall back to
                // `threadDetail` + `threadEvents` without surfacing a fatal connection error.
                let mut mapped = RequestFailure::new("INVALID_REQUEST", failure.message);
                mapped.status = 400;
                mapped.holder = failure.holder;
                mapped.user_message = failure.user_message;
                mapped.action = failure.action;
                mapped
            } else {
                failure
            }
        })?;
    seen.names.localize(&mut value);
    Ok(value)
}

/// The holder's snapshot read, localized and kept as the names for the calls after it.
pub async fn read_holder_snapshot(route: &HolderRoute<'_>) -> Result<HolderSeen, RequestFailure> {
    let read = Operation::SupervisorRead {
        request: SupervisorReadAction::Snapshot,
        supervisor_id: Some(crate::hub_runtime::hosted_bot_or_default().to_string()),
    };
    let mut snapshot = route
        .link
        .forward(route.holder, route.hosts, route.account, read)
        .await?;
    let own = route.hosts.list().await.map_err(|error| {
        RequestFailure::new(
            "INVENTORY_INCOMPLETE",
            format!("this machine's paired hosts could not be read: {error}"),
        )
    })?;
    // The holder answered, so it is paired; gone from the inventory now, it moved or was
    // unpaired in between: report it like an unpaired holder, never cache names without it.
    let Some(holder_host) = own
        .iter()
        .find(|host| route.holder.machine_id.as_deref() == Some(host.machine_id.as_str()))
        .map(|host| host.host_id.clone())
    else {
        return Err(ferryx_hub::holder::standby_failure(
            route.holder.machine_id.as_deref(),
            route.holder.label.as_deref(),
        ));
    };
    let names = HolderNames::of(&holder_host, &own, &snapshot);
    names.localize(&mut snapshot);
    let seen = HolderSeen {
        holder: route.holder.machine_id.clone(),
        names,
        snapshot,
        reached_at_ms: super::panel::unix_ms(),
    };
    route.link.set_seen(seen.clone());
    Ok(seen)
}

/// The holder does not know `cancelTurn`: it is older than stopping a reply, which goes on there.
fn stop_unsupported(holder: &Holder) -> RequestFailure {
    let name = holder
        .label
        .as_deref()
        .or(holder.machine_id.as_deref())
        .unwrap_or("The computer running this bot");
    RequestFailure::new(
        "CHAT_STOP_UNSUPPORTED",
        format!("{name} runs an older Ferryx that can't stop a reply. The reply goes on there; update Ferryx on it to stop replies from here"),
    )
}

fn unmapped(code: &str, host: &str) -> RequestFailure {
    RequestFailure::new(
        code,
        format!("the supervisor holder has no name for the pane host {host}"),
    )
}

/// The paired operation for `call`, every host and session ref it names put in the holder's
/// names. A pane of this machine the holder has no name for is refused before anything is sent.
fn holder_operation(names: &HolderNames, call: HolderCall) -> Result<Operation, RequestFailure> {
    let host = |host: &str| {
        names
            .to_holder_host(host)
            .map_err(|code| unmapped(code, host))
    };
    let bot = Some(
        super::chat_outbox::bound_bot()
            .unwrap_or_else(crate::hub_runtime::hosted_bot_or_default)
            .to_string(),
    );
    Ok(match call {
        HolderCall::Read(request) => Operation::SupervisorRead {
            request,
            supervisor_id: bot,
        },
        HolderCall::Converse {
            text,
            mentions,
            request_id,
            question_id,
        } => {
            let mentions = mentions
                .iter()
                .map(|mention| {
                    names
                        .to_holder_ref(mention)
                        .map_err(|code| unmapped(code, mention))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Operation::SupervisorConverse {
                input: json!({ "text": text, "mentions": mentions, "requestId": request_id, "questionId": question_id }),
                supervisor_id: bot,
            }
        }
        HolderCall::Control(action) => {
            let action = match action {
                SupervisorPeerControl::HandOver {
                    host_id,
                    session_id,
                    instruction,
                } => SupervisorPeerControl::HandOver {
                    host_id: host(&host_id)?,
                    session_id,
                    instruction,
                },
                SupervisorPeerControl::Team {
                    host_id: Some(target),
                    operation,
                } => SupervisorPeerControl::Team {
                    host_id: Some(host(&target)?),
                    operation,
                },
                SupervisorPeerControl::Dispatch {
                    request:
                        SupervisorDispatchAction::Submit {
                            message_id,
                            body,
                            host_id,
                            session_id,
                            work,
                        },
                } => {
                    // A pane on this machine is bound with no host; the holder's `None` is itself.
                    let bound = match (&host_id, &session_id) {
                        (Some(target), _) => Some(host(target)?),
                        (None, Some(_)) => Some(host(ferryx_hub::agent_control::LOCAL_HOST_ID)?),
                        (None, None) => None,
                    };
                    let host_id =
                        bound.filter(|target| target != ferryx_hub::agent_control::LOCAL_HOST_ID);
                    SupervisorPeerControl::Dispatch {
                        request: SupervisorDispatchAction::Submit {
                            message_id,
                            body,
                            host_id,
                            session_id,
                            work,
                        },
                    }
                }
                other => other,
            };
            let action = serde_json::to_value(&action)
                .map_err(|error| RequestFailure::new("INVALID_REQUEST", error.to_string()))?;
            Operation::SupervisorControl {
                action,
                supervisor_id: bot,
            }
        }
        HolderCall::Chat(op) => Operation::SupervisorPeerChat {
            op: serde_json::to_value(&op)
                .map_err(|error| RequestFailure::new("INVALID_REQUEST", error.to_string()))?,
            supervisor_id: bot,
        },
        HolderCall::MemorySync(exchange) => Operation::SupervisorPeerMemorySync {
            exchange: serde_json::to_value(&exchange)
                .map_err(|error| RequestFailure::new("INVALID_REQUEST", error.to_string()))?,
        },
    })
}

/// The fields of the desktop snapshot that are the holder's on a standby.
const HOLDER_SNAPSHOT_FIELDS: [&str; 4] = ["lanes", "watched", "actions", "supervisor"];

/// The desktop snapshot on a standby: this daemon's own lease fields in `hub`, and the
/// supervisor state from the holder's snapshot read. `hub.holderView` says when the holder was
/// last reached (`reachedAtMs`) and why it was not now (`error`); after a failed read the last
/// one read is shown, so the panel is never blanked by a holder that went away.
/// `hub.selfHostIdOnHolder` is this machine's name on the holder.
pub async fn holder_snapshot(route: &HolderRoute<'_>, mut local: Value) -> Value {
    let read = read_holder_snapshot(route).await;
    let error = read
        .as_ref()
        .err()
        .map(|failure| json!({ "code": failure.code, "message": failure.message }));
    let seen = read.ok().or_else(|| route.link.seen_from(route.holder));
    if let (Some(seen), Some(fields)) = (&seen, local.as_object_mut()) {
        for key in HOLDER_SNAPSHOT_FIELDS {
            fields.insert(
                key.into(),
                seen.snapshot.get(key).cloned().unwrap_or(Value::Null),
            );
        }
    }
    if let Some(hub) = local.get_mut("hub").and_then(Value::as_object_mut) {
        hub.insert(
            "holderView".into(),
            json!({ "reachedAtMs": seen.as_ref().map(|seen| seen.reached_at_ms), "error": error }),
        );
        hub.insert(
            "selfHostIdOnHolder".into(),
            json!(seen
                .as_ref()
                .and_then(|seen| seen.names.self_on_holder.clone())),
        );
    }
    local
}

#[cfg(test)]
mod resume_stream_tests {
    use super::*;
    use crate::hub_runtime::holder_link::tests::{holder, host, FakeAccount, FakeHosts};
    use crate::paired_host::client::ClientError;
    use crate::paired_host::inventory::AuthStatus;
    use ferryx_hub::supervisor_chat::ops::ChatOp;

    #[tokio::test]
    async fn resume_stream_invalid_request_from_older_holder_stays_400_invalid_request() {
        let link = HolderLink::new();
        let hosts = FakeHosts::default();
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        let holder = holder();
        link.set_seen(HolderSeen {
            holder: holder.machine_id.clone(),
            names: HolderNames::default(),
            snapshot: json!({}),
            reached_at_ms: 1,
        });
        hosts.replies.lock().push_back(Err(ClientError {
            code: "INVALID_REQUEST".into(),
            machine_error: Some(Box::new(crate::remote::machine_protocol::MachineError {
                code: "INVALID_REQUEST".into(),
                message: "unknown chat op `resumeStream`".into(),
                retryable: false,
                request_id: "req-old".into(),
                details: serde_json::Map::new(),
            })),
            request_id: None,
            ambiguous: false,
        }));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let route = HolderRoute {
            link: &link,
            holder: &holder,
            hosts: &hosts,
            account: &account,
        };
        let failure = forward(
            &route,
            HolderCall::Chat(ChatOp::ResumeStream {
                thread_id: "thr-1".into(),
                after_seq: Some(4),
            }),
        )
        .await
        .expect_err("older holder rejects unknown op");
        assert_eq!(failure.code, "INVALID_REQUEST");
        assert_eq!(failure.status, 400);
    }
}
