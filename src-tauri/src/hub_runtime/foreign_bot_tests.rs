use super::*;
use crate::hub_runtime::holder_link::tests::{FakeAccount, FakeHosts};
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
