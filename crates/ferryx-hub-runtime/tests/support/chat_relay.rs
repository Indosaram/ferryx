//! The relay claim fixture shared by the chat token suite here and the daemon's chat wiring suite.

use ferryx_account::store::{AccountStore, MachineRecord, UserRecord};
use ferryx_account::supervisor_bots::{self as bots, BotError};
use ferryx_account::supervisor_lease::{self as lease, lease_transaction};
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::usage::sha256_hex;
use ferryx_hub_runtime::daemon::supervisor_lease_client::LeaseTransport;
use ferryx_hub_runtime::hub_runtime::chat_tokens::Transport;
use ferryx_remote_gateway::remote::protocol::{
    SupervisorBotAck, SupervisorBotOutcome, SupervisorBotRequest, SupervisorLeaseAck,
    SupervisorLeaseRequest, SupervisorTokenClaim, SupervisorTokenFingerprint,
};
use ferryx_remote_gateway::remote::relay_client::LeaseCallError;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub(crate) const USER: &str = "u1";
pub(crate) const HOLDER: &str = "mach-holder";
pub(crate) const STANDBY: &str = "mach-standby";
pub(crate) const APP: &str = "SLACK_APP_TOKEN";
pub(crate) const BOT: &str = "SLACK_BOT_TOKEN";
pub(crate) const TG: &str = "FERRYX_HUB_TELEGRAM_TOKEN";
pub(crate) const BOUND: Duration = Duration::from_secs(10);

/// The account's claims in a real relay store, so a claim is decided as the relay decides it.
pub(crate) struct Relay {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) work: SupervisorId,
    pub(crate) reachable: Mutex<bool>,
    /// The platform whose claims get no answer while the others do.
    pub(crate) cut: Mutex<Option<&'static str>>,
    pub(crate) registry: bool,
    pub(crate) session: watch::Sender<Option<bool>>,
    pub(crate) sent: Mutex<Vec<String>>,
    pub(crate) hold: Mutex<Option<Hold>>,
}

/// Parks the next claim `on` picks: it reports that it arrived, then waits to be let through.
struct Hold {
    on: fn(&SupervisorTokenClaim) -> bool,
    arrived: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

impl Relay {
    pub(crate) fn new(registry: bool) -> Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AccountStore::default();
        store.users.insert(
            USER.into(),
            UserRecord {
                user_id: USER.into(),
                email: "u1@test.local".into(),
                created_at: 1,
            },
        );
        store.machines.insert(
            "rec-holder".into(),
            MachineRecord {
                machine_record_id: "rec-holder".into(),
                owner_user_id: USER.into(),
                machine_id: HOLDER.into(),
                display_name: "Holder".into(),
                public_key: "pk".into(),
                attach_public_key: "apk".into(),
                relay_origin: "https://relay.test".into(),
                platform: "linux".into(),
                enrollment_epoch: 1,
                enrolled_at: 1,
                last_seen_at: 0,
                device_key: None,
            },
        );
        store.save(dir.path()).unwrap();
        let work = lease_transaction(dir.path(), |tx| bots::create(tx, USER, "work", 1))
            .unwrap()
            .supervisor_id;
        lease_transaction(dir.path(), |tx| {
            for bot in ["default", work.as_str()] {
                lease::acquire(tx, USER, bot, HOLDER, 1, None, false).unwrap();
            }
            Ok::<_, BotError>(())
        })
        .unwrap();
        Arc::new(Self {
            dir,
            work: SupervisorId::parse(&work).unwrap(),
            reachable: Mutex::new(true),
            cut: Mutex::new(None),
            registry,
            session: watch::channel(Some(true)).0,
            sent: Mutex::new(Vec::new()),
            hold: Mutex::new(None),
        })
    }

    pub(crate) fn set_reachable(&self, reachable: bool) {
        *self.reachable.lock() = reachable;
        self.session.send_replace(Some(true));
    }

    /// Runs `round`, and `landing` while the first claim `on` picks is on its way to the relay.
    pub(crate) async fn while_parked(
        &self,
        on: fn(&SupervisorTokenClaim) -> bool,
        round: impl std::future::Future<Output = ()>,
        landing: impl std::future::Future<Output = ()>,
    ) {
        let (arrived, pending) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        *self.hold.lock() = Some(Hold {
            on,
            arrived,
            release: held,
        });
        tokio::join!(round, async {
            tokio::time::timeout(BOUND, pending)
                .await
                .expect("the claim arrives")
                .unwrap();
            landing.await;
            release.send(()).unwrap();
        });
    }

    /// How many claims naming a token were sent for `bot`.
    pub(crate) fn token_claims_of(&self, bot: &SupervisorId) -> usize {
        let owner = format!("\"supervisorId\":\"{bot}\"");
        let sent = self.sent.lock();
        sent.iter()
            .filter(|request| request.contains(&owner) && request.contains("sha256"))
            .count()
    }

    /// `work` already claims `token`.
    pub(crate) fn taken_by_work(&self, platform: &str, token: &str) {
        let fingerprint = SupervisorTokenFingerprint {
            platform: platform.into(),
            sha256: sha256_hex(token),
        };
        lease_transaction(self.dir.path(), |tx| {
            bots::claim_tokens(tx, USER, self.work.as_str(), &[fingerprint], 2)
        })
        .unwrap();
    }

    pub(crate) fn machine(self: &Arc<Self>, machine: &'static str) -> Transport {
        Some(Arc::new(Session {
            relay: self.clone(),
            machine,
        }))
    }
}

struct Session {
    relay: Arc<Relay>,
    machine: &'static str,
}

#[async_trait::async_trait]
impl LeaseTransport for Session {
    fn subscribe_capability(&self) -> watch::Receiver<Option<bool>> {
        self.relay.session.subscribe()
    }

    async fn call(
        &self,
        _request: SupervisorLeaseRequest,
    ) -> Result<SupervisorLeaseAck, LeaseCallError> {
        Err(LeaseCallError::Unsupported)
    }

    async fn bot_call(
        &self,
        request: SupervisorBotRequest,
    ) -> Result<SupervisorBotAck, LeaseCallError> {
        let relay = &self.relay;
        if !*relay.reachable.lock() {
            return Err(LeaseCallError::NotConnected);
        }
        if !relay.registry {
            return Err(LeaseCallError::Unsupported);
        }
        relay
            .sent
            .lock()
            .push(serde_json::to_string(&request).unwrap());
        let SupervisorBotRequest::SupervisorTokenClaim(claim) = request else {
            panic!("only token claims are sent");
        };
        let cut = *relay.cut.lock();
        if claim
            .fingerprints
            .iter()
            .any(|token| Some(token.platform.as_str()) == cut)
        {
            return Err(LeaseCallError::NotConnected);
        }
        let hold = relay.hold.lock().take_if(|hold| (hold.on)(&claim));
        if let Some(hold) = hold {
            let _ = hold.arrived.send(());
            let _ = hold.release.await;
        }
        let (dir, machine) = (relay.dir.path().to_path_buf(), self.machine);
        let request_id = claim.request_id.clone();
        let result = tokio::task::spawn_blocking(move || {
            lease_transaction(&dir, |tx| {
                let (bot, tokens) = (&claim.supervisor_id, &claim.fingerprints);
                let revision = bots::claim_tokens(tx, USER, bot, tokens, 2)?;
                if claim.replace {
                    bots::release_other_tokens(
                        tx,
                        USER,
                        bot,
                        tokens,
                        machine,
                        claim.release_before_revision,
                        2,
                    )?;
                }
                Ok::<_, BotError>(revision)
            })
        })
        .await
        .unwrap();
        let (outcome, conflict, claim_revision) = match result {
            Ok(revision) => (SupervisorBotOutcome::Ok, None, Some(revision)),
            Err(BotError::TokenInUse(conflict)) => {
                (SupervisorBotOutcome::Refused, Some(conflict), None)
            }
            Err(error) => panic!("claim: {error}"),
        };
        Ok(SupervisorBotAck {
            request_id,
            outcome,
            bots: None,
            bot: None,
            reason_code: None,
            conflict,
            claim_revision,
        })
    }
}
