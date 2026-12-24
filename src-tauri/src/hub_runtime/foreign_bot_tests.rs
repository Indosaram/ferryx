use super::*;
use crate::hub_runtime::holder_link::tests::{FakeAccount, FakeHosts};
use crate::paired_host::inventory::HostView;
use crate::paired_host::service::RedeemGrantRequest;
use crate::remote::protocol::{
    SupervisorBotAck, SupervisorBotEntry, SupervisorBotHolder, SupervisorBotOutcome,
    SupervisorBotRequest, SupervisorLeaseAck, SupervisorLeaseRequest,
};
use crate::remote::relay_client::LeaseCallError;
use serde_json::json;
use std::sync::Mutex;
use tokio::sync::watch;

/// A relay naming the queued machines as holder, one per lookup.
struct Relay {
    holders: Mutex<Vec<&'static str>>,
    capability: watch::Sender<Option<bool>>,
}

#[async_trait::async_trait]
impl LeaseTransport for Relay {
    fn subscribe_capability(&self) -> watch::Receiver<Option<bool>> {
        self.capability.subscribe()
    }

    async fn call(
        &self,
        _request: SupervisorLeaseRequest,
    ) -> Result<SupervisorLeaseAck, LeaseCallError> {
        panic!("a holder lookup never sends a lease frame");
    }

    async fn bot_call(
        &self,
        request: SupervisorBotRequest,
    ) -> Result<SupervisorBotAck, LeaseCallError> {
        let SupervisorBotRequest::SupervisorHolderLookup(lookup) = request else {
            panic!("only holder lookups are sent");
        };
        let machine = self.holders.lock().unwrap().remove(0);
        Ok(SupervisorBotAck {
            request_id: lookup.request_id,
            outcome: SupervisorBotOutcome::Ok,
            bots: None,
            bot: Some(SupervisorBotEntry {
                supervisor_id: lookup.supervisor_id,
                name: "work".into(),
                created_at: None,
                holder: Some(SupervisorBotHolder {
                    machine_id: machine.into(),
                    label: None,
                    fence: 1,
                    expires_in_secs: 60,
                }),
                hosted_by: Vec::new(),
            }),
            reason_code: None,
            conflict: None,
            claim_revision: None,
        })
    }
}

#[tokio::test]
async fn a_holder_that_no_longer_hosts_the_bot_is_looked_up_again_once() {
    let relay = Relay {
        holders: Mutex::new(vec!["mach-old", "mach-new"]),
        capability: watch::channel(Some(true)).0,
    };
    let hosts = FakeHosts::default();
    let mut refusal = crate::hub_runtime::holder_link::tests::service_forbidden(Default::default());
    if let Some(machine) = refusal.machine_error.as_mut() {
        machine.code = "SUPERVISOR_NOT_HOSTED".into();
    }
    hosts.replies.lock().push_back(Err(refusal));
    let account = FakeAccount {
        session: true,
        grants: Default::default(),
    };
    let work = SupervisorId::parse("work").unwrap();
    let operation = Operation::SupervisorConverse {
        input: json!({"requestId": "req-1", "text": "hi"}),
        supervisor_id: Some("work".into()),
    };

    let answer = call_over(
        &HolderLookup::new(),
        &HolderLink::new(),
        &relay,
        &hosts,
        &account,
        &work,
        operation,
    )
    .await;

    assert_eq!(answer.unwrap(), json!({"ok": true}));
    let sent = hosts.sent.lock();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].0, "host-mach-old");
    assert_eq!(sent[1].0, "host-mach-new");
    assert_eq!(sent[0].1, sent[1].1, "the retry keeps the request id");
}

/// Memory cursors are kept for each machine, so an exchange is never answered by another one.
#[tokio::test]
async fn a_call_to_one_holder_is_not_answered_by_the_next() {
    let hosts = FakeHosts::default();
    let mut refusal = crate::hub_runtime::holder_link::tests::service_forbidden(Default::default());
    if let Some(machine) = refusal.machine_error.as_mut() {
        machine.code = "SUPERVISOR_NOT_HOSTED".into();
    }
    hosts.replies.lock().push_back(Err(refusal));
    let account = FakeAccount {
        session: true,
        grants: Default::default(),
    };

    let answer = call_known_holder(
        &HolderLookup::new(),
        &HolderLink::new(),
        &hosts,
        &account,
        &SupervisorId::parse("work").unwrap(),
        &Holder {
            machine_id: Some("mach-old".into()),
            label: None,
        },
        Operation::SupervisorPeerMemorySync {
            exchange: json!({}),
        },
    )
    .await;

    assert_eq!(answer.unwrap_err().code, "SUPERVISOR_NOT_HOSTED");
    let sent = hosts.sent.lock();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "host-mach-old");
}

/// [`FakeHosts`], keeping each operation so its bot can be read.
#[derive(Default)]
struct Recorded {
    hosts: FakeHosts,
    operations: Mutex<Vec<Operation>>,
}

#[async_trait::async_trait]
impl PairedHosts for Recorded {
    async fn list(&self) -> Result<Vec<HostView>, String> {
        self.hosts.list().await
    }

    async fn redeem(&self, request: RedeemGrantRequest) -> Result<HostView, String> {
        self.hosts.redeem(request).await
    }

    async fn send(
        &self,
        host: &HostView,
        operation: Operation,
    ) -> Result<serde_json::Value, crate::paired_host::client::ClientError> {
        self.operations.lock().unwrap().push(operation.clone());
        self.hosts.send(host, operation).await
    }
}

/// A decision card shown for a bot held elsewhere is answered by its holder, not refused here.
#[tokio::test]
async fn a_recovery_card_answer_for_a_bot_held_elsewhere_reaches_its_holder() {
    let relay = Relay {
        holders: Mutex::new(vec!["mach-b"; 2]),
        capability: watch::channel(Some(true)).0,
    };
    let lookup = HolderLookup::new();
    let hosts = Recorded::default();
    let account = FakeAccount {
        session: true,
        grants: Default::default(),
    };
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(crate::terminal::TerminalService::default()),
        crate::WorkspaceRegistry::new(),
    ));
    let work = SupervisorId::parse("work").unwrap();
    // The holder's names are read first, then the answer is sent.
    hosts.hosts.replies.lock().push_back(Ok(json!({})));
    hosts.hosts.replies.lock().push_back(Ok(json!({})));
    let request = DaemonRequest::AgentControl {
        request: ferryx_agent_control_proto::AgentControlOp::Answer {
            session_id: "session".into(),
            prompt_id: format!("{}1", ferryx_hub::supervisor::recovery::CARD_PREFIX),
            screen_revision: "r1".into(),
            answer: crate::remote::reference_chat::types::ReferencePromptAnswer {
                option_index: Some(1),
                ..Default::default()
            },
            request_id: Some("request".into()),
        },
        host_id: None,
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: Some("work".into()),
    };

    let answer = forward_over(
        &lookup,
        &HolderLink::new(),
        &relay,
        &hosts,
        &account,
        &state,
        &work,
        &request,
    )
    .await
    .unwrap();

    assert!(
        matches!(answer, Some(DaemonResponse::AgentControlOk { .. })),
        "{answer:?}"
    );

    // A standby of the bot sends the same owner answer to the holder, not to its own scheduler.
    let holder = resolve_holder(&lookup, &relay, &work).await.unwrap();
    let link = HolderLink::new();
    let route = crate::hub_runtime::holder_forward::HolderRoute {
        link: &link,
        holder: &holder,
        hosts: &hosts,
        account: &account,
    };
    hosts.hosts.replies.lock().push_back(Ok(json!({})));
    hosts.hosts.replies.lock().push_back(Ok(json!({})));
    let standby =
        crate::hub_runtime::holder_forward::holder_response_via(&route, &state, &request, false)
            .await;
    assert!(
        matches!(standby, Some(DaemonResponse::AgentControlOk { .. })),
        "{standby:?}"
    );
}

/// The desktop's request for a bot held elsewhere is sent to its holder naming that bot, and the
/// view of one bot never falls back to what was read of another.
#[tokio::test]
async fn a_bot_held_elsewhere_is_read_and_written_on_its_holder_by_name() {
    use ferryx_hub::supervisor_chat::ops::ChatOp;
    let relay = Relay {
        holders: Mutex::new(vec!["mach-b"; 4]),
        capability: watch::channel(Some(true)).0,
    };
    let lookup = HolderLookup::new();
    let hosts = Recorded::default();
    let account = FakeAccount {
        session: true,
        grants: Default::default(),
    };
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(crate::terminal::TerminalService::default()),
        crate::WorkspaceRegistry::new(),
    ));
    let work = SupervisorId::parse("work").unwrap();
    let ops = SupervisorId::parse("ops").unwrap();
    let (work_link, ops_link) = (HolderLink::new(), HolderLink::new());
    let ask = |link, bot, request| {
        let (lookup, relay, hosts, account, state) = (&lookup, &relay, &hosts, &account, &state);
        async move { forward_over(lookup, link, relay, hosts, account, state, bot, &request).await }
    };
    let snapshot = || DaemonRequest::SupervisorSnapshot {
        supervisor_id: Some("work".into()),
    };
    hosts.hosts.replies.lock().push_back(Ok(json!({
        "lanes": [{"laneId": "lane-of-work"}],
        "hub": {"takeoverProblem": {"code": "OLDER_COPY", "message": "an older copy"}},
    })));

    let answer = ask(&work_link, &work, snapshot()).await.unwrap();

    let Some(DaemonResponse::SupervisorSnapshotOk { snapshot: view }) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(view["lanes"][0]["laneId"], "lane-of-work");
    assert_eq!(view["hub"]["role"], "standby");
    assert_eq!(view["hub"]["holderMachineId"], "mach-b");
    assert_eq!(view["hub"]["takeoverProblem"]["code"], "OLDER_COPY");
    assert_eq!(view["hub"]["holderView"]["error"], serde_json::Value::Null);

    let outbox = ask(
        &work_link,
        &work,
        DaemonRequest::SupervisorChatV1 {
            op: ChatOp::OutboxList {},
            supervisor_id: Some("work".into()),
        },
    )
    .await
    .unwrap();
    let Some(DaemonResponse::SupervisorChatOk { value }) = outbox else {
        panic!("{outbox:?}");
    };
    assert_eq!(value["entries"], json!([]));

    ask(
        &work_link,
        &work,
        DaemonRequest::SupervisorChatV1 {
            op: ChatOp::ListHarnesses {},
            supervisor_id: Some("work".into()),
        },
    )
    .await
    .unwrap();
    // A holder that does not know the stop says so; the owner is told the reply goes on there.
    let mut unknown = crate::hub_runtime::holder_link::tests::service_forbidden(Default::default());
    if let Some(machine) = unknown.machine_error.as_mut() {
        machine.code = "INVALID_REQUEST".into();
    }
    hosts.hosts.replies.lock().push_back(Err(unknown));
    let stopped = ask(
        &work_link,
        &work,
        DaemonRequest::SupervisorChatV1 {
            op: ChatOp::CancelTurn {
                thread_id: "thr-1".into(),
                request_id: "req-1".into(),
            },
            supervisor_id: Some("work".into()),
        },
    )
    .await
    .unwrap();
    let Some(DaemonResponse::Error { code, message, .. }) = stopped else {
        panic!("{stopped:?}");
    };
    assert_eq!(code.as_deref(), Some("CHAT_STOP_UNSUPPORTED"));
    assert!(message.contains("older Ferryx"), "{message}");

    let named: Vec<Option<String>> = hosts
        .operations
        .lock()
        .unwrap()
        .iter()
        .map(|operation| match operation {
            Operation::SupervisorRead { supervisor_id, .. }
            | Operation::SupervisorPeerChat { supervisor_id, .. } => supervisor_id.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(named, vec![Some("work".to_string()); 3]);

    // Another bot whose holder cannot be read shows nothing of the first.
    hosts.hosts.replies.lock().push_back(Err(
        crate::hub_runtime::holder_link::tests::service_forbidden(Default::default()),
    ));
    let answer = ask(
        &ops_link,
        &ops,
        DaemonRequest::SupervisorSnapshot {
            supervisor_id: Some("ops".into()),
        },
    )
    .await
    .unwrap();
    let Some(DaemonResponse::SupervisorSnapshotOk { snapshot: view }) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(view["lanes"], json!([]));
    assert!(
        view["hub"]["holderView"]["error"]["code"].is_string(),
        "{view}"
    );
}
