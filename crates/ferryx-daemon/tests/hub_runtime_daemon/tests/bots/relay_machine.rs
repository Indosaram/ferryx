//! In-process relay machine fixture driving `ferryx_relay::relay_server::RelayState`
//! and `ferryx_account::service::AccountState` behind `LeaseTransport`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use ferryx_account::mailer::FileMailer;
use ferryx_account::service::AccountState;
use ferryx_account::store::{token_hash, MachineRecord, SessionRecord, UserRecord};
use ferryx_foundation::util::now_secs;
use ferryx_relay::relay_server::RelayState;
use parking_lot::Mutex;

use crate::remote::protocol::{
    SupervisorBotAck, SupervisorBotRequest, SupervisorLeaseAck, SupervisorLeaseRelease,
    SupervisorLeaseRequest,
};

const LEASE_USER: &str = "user-1";
const OTHER_MACHINE_OWNER_ID: &str = "another-user";

fn test_account_state(
    temp_dir: &std::path::Path,
    user_id: &str,
    session_token: &str,
    owned_machine_id: &str,
    other_machine_id: &str,
) -> Arc<AccountState> {
    let mail_dir = temp_dir.join("mail");
    let mailer = Arc::new(FileMailer::with_dir(mail_dir));
    let account = Arc::new(AccountState::new(
        temp_dir.join("account"),
        "https://relay.test",
        mailer,
    ));
    let now = now_secs();
    account
        .mutate(|store| {
            store.users.insert(
                user_id.into(),
                UserRecord {
                    user_id: user_id.into(),
                    email: "test@example.com".into(),
                    created_at: now,
                },
            );
            store.sessions.insert(
                token_hash(session_token),
                SessionRecord {
                    user_id: user_id.into(),
                    expires_at: now + 3600,
                },
            );
            store.users.insert(
                OTHER_MACHINE_OWNER_ID.into(),
                UserRecord {
                    user_id: OTHER_MACHINE_OWNER_ID.into(),
                    email: "other-owner@example.com".into(),
                    created_at: now,
                },
            );
            store.machines.insert(
                "rec-owned".into(),
                MachineRecord {
                    machine_record_id: "rec-owned".into(),
                    owner_user_id: user_id.into(),
                    machine_id: owned_machine_id.into(),
                    display_name: "Owned Machine".into(),
                    public_key: "pubkey-1".into(),
                    attach_public_key: "attachkey-1".into(),
                    relay_origin: "https://relay.test".into(),
                    platform: "linux".into(),
                    enrollment_epoch: 1,
                    enrolled_at: now,
                    last_seen_at: now,
                    device_key: None,
                },
            );
            store.machines.insert(
                "rec-other".into(),
                MachineRecord {
                    machine_record_id: "rec-other".into(),
                    owner_user_id: OTHER_MACHINE_OWNER_ID.into(),
                    machine_id: other_machine_id.into(),
                    display_name: "Other Machine".into(),
                    public_key: "pubkey-2".into(),
                    attach_public_key: "attachkey-2".into(),
                    relay_origin: "https://relay.test".into(),
                    platform: "linux".into(),
                    enrollment_epoch: 1,
                    enrolled_at: now,
                    last_seen_at: now,
                    device_key: None,
                },
            );
            Ok(())
        })
        .expect("setup test account store");
    account
}

/// Enrolls a second machine of `user-1` next to the fixture's `owned-machine`.
fn add_second_machine(account: &AccountState) {
    let now = now_secs();
    account
        .mutate(|store| {
            store.machines.insert(
                "rec-second".into(),
                MachineRecord {
                    machine_record_id: "rec-second".into(),
                    owner_user_id: LEASE_USER.into(),
                    machine_id: "second-machine".into(),
                    display_name: "Second Machine".into(),
                    public_key: "pubkey-3".into(),
                    attach_public_key: "attachkey-3".into(),
                    relay_origin: "https://relay.test".into(),
                    platform: "linux".into(),
                    enrollment_epoch: 1,
                    enrolled_at: now,
                    last_seen_at: now,
                    device_key: None,
                },
            );
            Ok(())
        })
        .expect("enroll second machine");
}

/// A relay with account state: `owned-machine` and `second-machine` belong to `user-1`,
/// `other-machine` to another account. Each control key is bound as an authenticated
/// socket would bind it.
fn lease_relay(tmp: &std::path::Path) -> (RelayState, Arc<AccountState>) {
    let account = test_account_state(
        tmp,
        LEASE_USER,
        "session-token",
        "owned-machine",
        "other-machine",
    );
    add_second_machine(&account);
    let state = RelayState::new_with_key_store(vec![], tmp.join("keys.json")).unwrap();
    state.set_account_state(account.clone());
    // Clear startup quarantine unless a test simulates a restart.
    state.test_clear_lease_quarantine();
    state.test_insert_machine_public_key("owned-machine", "pubkey-1");
    state.test_insert_machine_public_key("other-machine", "pubkey-2");
    state.test_insert_machine_public_key("second-machine", "pubkey-3");
    (state, account)
}

/// How the answer to a lease release goes missing.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ReleaseFault {
    /// The relay recorded it; the answer is lost.
    AnswerLost,
    /// Nothing arrives and the call does not end.
    Unanswered,
}

/// One machine's control session with a real relay over a real account store.
pub(crate) struct RelayMachine {
    state: RelayState,
    pub(crate) machine: &'static str,
    /// How far the relay's clock is ahead of the real one for this machine's requests.
    pub(crate) ahead: AtomicU64,
    /// The relay records the next report that this machine hosts this bot, and its answer is
    /// lost. Other reports are answered: the machine sends them whenever it likes.
    pub(crate) lose_report_answer: Mutex<Option<String>>,
    /// While set, no request reaches the relay.
    pub(crate) down: AtomicBool,
    pub(crate) release_fault: Mutex<Option<ReleaseFault>>,
    /// Every lease release the relay answered.
    pub(crate) released: Mutex<Vec<SupervisorLeaseRelease>>,
    /// Every request of this machine and its answer, with when each came.
    calls: Mutex<Vec<(std::time::Instant, String)>>,
    /// How many `calls` there are, sent at each one.
    called: tokio::sync::watch::Sender<usize>,
    /// What the machine told the relay it hosts, each sent once the relay recorded it.
    hosting: tokio::sync::watch::Sender<Vec<String>>,
    capability: tokio::sync::watch::Sender<Option<bool>>,
}

impl RelayMachine {
    /// Two machines of one account on one relay.
    pub(crate) fn pair(tmp: &std::path::Path) -> [Arc<Self>; 2] {
        let (state, _account) = lease_relay(tmp);
        ["owned-machine", "second-machine"].map(|machine| {
            Arc::new(Self {
                state: state.clone(),
                machine,
                ahead: Default::default(),
                lose_report_answer: Default::default(),
                down: Default::default(),
                release_fault: Default::default(),
                released: Default::default(),
                calls: Default::default(),
                called: tokio::sync::watch::channel(0).0,
                hosting: tokio::sync::watch::channel(Vec::new()).0,
                capability: tokio::sync::watch::channel(Some(true)).0,
            })
        })
    }

    pub(crate) fn hosting(&self) -> tokio::sync::watch::Receiver<Vec<String>> {
        self.hosting.subscribe()
    }

    /// Closes this machine's relay session, or opens one.
    pub(crate) fn connect(&self, connected: bool) {
        self.down.store(!connected, Ordering::SeqCst);
        self.capability.send_replace(connected.then_some(true));
    }

    fn note(&self, call: String) {
        self.calls.lock().push((std::time::Instant::now(), call));
        self.called.send_modify(|calls| *calls += 1);
    }

    /// Changes at each request of this machine and at each answer.
    pub(crate) fn called(&self) -> tokio::sync::watch::Receiver<usize> {
        self.called.subscribe()
    }

    /// The requests and answers since `start`, one per line, for a failure message.
    pub(crate) fn calls_since(&self, start: std::time::Instant) -> String {
        let calls = self.calls.lock();
        let since = calls.iter().filter(|(at, _)| *at >= start);
        since
            .map(|(at, call)| format!("\n  +{:?} {call}", at.duration_since(start)))
            .collect()
    }

    fn now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + self.ahead.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl crate::daemon::supervisor_lease_client::LeaseTransport for RelayMachine {
    fn subscribe_capability(&self) -> tokio::sync::watch::Receiver<Option<bool>> {
        self.capability.subscribe()
    }

    fn bots_capable(&self) -> bool {
        true
    }

    async fn call(
        &self,
        request: SupervisorLeaseRequest,
    ) -> Result<SupervisorLeaseAck, crate::remote::relay_client::LeaseCallError> {
        self.note(format!("asks {request:?}"));
        if self.down.load(Ordering::SeqCst) {
            return Err(crate::remote::relay_client::LeaseCallError::NotConnected);
        }
        let fault = matches!(request, SupervisorLeaseRequest::SupervisorLeaseRelease(_))
            .then(|| *self.release_fault.lock())
            .flatten();
        if fault == Some(ReleaseFault::Unanswered) {
            std::future::pending::<()>().await;
        }
        let ack = self
            .state
            .test_answer_supervisor_lease(self.machine, &request, self.now())
            .await;
        self.note(format!("is answered {ack:?}"));
        if let SupervisorLeaseRequest::SupervisorLeaseRelease(release) = request {
            self.released.lock().push(release);
        }
        if fault == Some(ReleaseFault::AnswerLost) {
            return Err(crate::remote::relay_client::LeaseCallError::Timeout);
        }
        Ok(ack)
    }

    async fn bot_call(
        &self,
        request: SupervisorBotRequest,
    ) -> Result<SupervisorBotAck, crate::remote::relay_client::LeaseCallError> {
        self.note(format!("asks {request:?}"));
        if self.down.load(Ordering::SeqCst) {
            return Err(crate::remote::relay_client::LeaseCallError::NotConnected);
        }
        let ack = self
            .state
            .test_answer_supervisor_bot(self.machine, &request, self.now())
            .await;
        self.note(format!("is answered {:?}", ack.outcome));
        if let SupervisorBotRequest::SupervisorBotList(list) = request {
            if let Some(hosting) = list.hosting {
                let lost = self
                    .lose_report_answer
                    .lock()
                    .take_if(|bot| *bot == hosting)
                    .is_some();
                self.hosting.send_modify(|sent| sent.push(hosting));
                if lost {
                    return Err(crate::remote::relay_client::LeaseCallError::Timeout);
                }
            }
        }
        Ok(ack)
    }
}
