use super::*;
use crate::account::store::{AccountStore, UserRecord};
use crate::account::supervisor_bots::{self as bots, BotError};
use crate::account::supervisor_lease::lease_transaction;
use crate::remote::protocol::{SupervisorBotAck, SupervisorLeaseAck, SupervisorLeaseRequest};
use parking_lot::Mutex;
use tokio::sync::watch;

const USER: &str = "u1";
const SLACK_APP: &str = "xapp-shared-secret";
const SLACK_BOT: &str = "xoxb-shared-secret";
const BOUND: Duration = Duration::from_secs(10);

/// The account's claims in a real relay store, so a claim is decided as the relay decides it.
struct Relay {
    dir: tempfile::TempDir,
    work: SupervisorId,
    reachable: Mutex<bool>,
    registry: bool,
    session: watch::Sender<Option<bool>>,
    sent: Mutex<Vec<String>>,
    /// Holds two claims until both were sent.
    together: Option<std::sync::Arc<std::sync::Barrier>>,
    calls: std::sync::atomic::AtomicUsize,
    unanswered: watch::Sender<u32>,
}

impl Relay {
    fn new(registry: bool, together: bool) -> Arc<Self> {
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
        store.save(dir.path()).unwrap();
        let work = lease_transaction(dir.path(), |tx| bots::create(tx, USER, "work", 1))
            .unwrap()
            .supervisor_id;
        Arc::new(Self {
            dir,
            work: SupervisorId::parse(&work).unwrap(),
            reachable: Mutex::new(true),
            registry,
            session: watch::channel(Some(true)).0,
            sent: Mutex::new(Vec::new()),
            together: together.then(|| std::sync::Arc::new(std::sync::Barrier::new(2))),
            calls: Default::default(),
            unanswered: watch::channel(0).0,
        })
    }

    fn set_reachable(&self, reachable: bool) {
        *self.reachable.lock() = reachable;
        self.session.send_replace(Some(true));
    }

    fn check(&self, bot: &SupervisorId, secrets: &[(&str, &str)]) -> Check {
        Check {
            bot: bot.clone(),
            tokens: configured_fingerprints(|name| {
                secrets
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }),
            cache: self.dir.path().join(format!("{bot}-{CACHE_FILE}")),
        }
    }

    async fn arm(self: &Arc<Self>, check: Check) -> &'static ChatGate {
        let gate: &'static ChatGate = Box::leak(Box::default());
        let relay: Arc<dyn LeaseTransport> = self.clone();
        let (_published, changes) = watch::channel(0);
        tokio::time::timeout(
            BOUND,
            check.enforce(gate, move || Some(relay.clone()), changes),
        )
        .await
        .expect("the claim settles");
        gate
    }
}

#[async_trait::async_trait]
impl LeaseTransport for Relay {
    fn subscribe_capability(&self) -> watch::Receiver<Option<bool>> {
        self.session.subscribe()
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
        if !self.registry {
            return Err(LeaseCallError::Unsupported);
        }
        if !*self.reachable.lock() {
            self.unanswered.send_modify(|calls| *calls += 1);
            return Err(LeaseCallError::NotConnected);
        }
        self.sent
            .lock()
            .push(serde_json::to_string(&request).unwrap());
        let SupervisorBotRequest::SupervisorTokenClaim(claim) = request else {
            panic!("only token claims are sent");
        };
        // Only the two first claims meet: a refused bot claims again on its own.
        let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2;
        let together = self.together.clone().filter(|_| first);
        let dir = self.dir.path().to_path_buf();
        let supervisor_id = claim.supervisor_id.clone();
        let fingerprints = claim.fingerprints.clone();
        let result = tokio::task::spawn_blocking(move || {
            if let Some(together) = together {
                together.wait();
            }
            lease_transaction(&dir, |tx| {
                bots::claim_tokens(tx, USER, &supervisor_id, &fingerprints, 2)
            })
        })
        .await
        .unwrap();
        let (outcome, conflict) = match result {
            Ok(()) => (SupervisorBotOutcome::Ok, None),
            Err(BotError::TokenInUse(conflict)) => (SupervisorBotOutcome::Refused, Some(conflict)),
            Err(error) => panic!("claim: {error}"),
        };
        Ok(SupervisorBotAck {
            request_id: claim.request_id,
            outcome,
            bots: None,
            bot: None,
            reason_code: None,
            conflict,
        })
    }
}

const SLACK_PAIR: &[(&str, &str)] = &[
    ("SLACK_APP_TOKEN", SLACK_APP),
    ("SLACK_BOT_TOKEN", SLACK_BOT),
];

#[tokio::test]
async fn a_token_another_bot_uses_is_refused_naming_it_and_a_different_one_is_accepted() {
    let relay = Relay::new(true, false);
    let default = SupervisorId::default();
    let work = relay.work.clone();
    let first = relay.arm(relay.check(&default, SLACK_PAIR)).await;
    assert!(first.all().is_empty());

    let gate = relay
        .arm(relay.check(
            &work,
            &[
                ("SLACK_BOT_TOKEN", SLACK_BOT),
                ("FERRYX_HUB_TELEGRAM_TOKEN", "1:work-telegram"),
            ],
        ))
        .await;
    let refused = gate.withheld(chat_gate::SLACK).expect("slack refused");
    assert_eq!(refused.code, "CHAT_TOKEN_IN_USE");
    assert!(refused.message.contains("(default)"), "{}", refused.message);
    assert!(!refused.message.contains(SLACK_BOT));
    assert_eq!(gate.withheld(chat_gate::TELEGRAM), None);

    let other = relay
        .arm(relay.check(&work, &[("SLACK_BOT_TOKEN", "xoxb-work")]))
        .await;
    assert!(other.all().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_bots_claiming_one_token_at_once_leave_exactly_one_holding_it() {
    let relay = Relay::new(true, true);
    let default = SupervisorId::default();
    let work = relay.work.clone();
    let (a, b) = tokio::join!(
        relay.arm(relay.check(&default, SLACK_PAIR)),
        relay.arm(relay.check(&work, SLACK_PAIR)),
    );
    assert_ne!(
        a.withheld(chat_gate::SLACK).is_some(),
        b.withheld(chat_gate::SLACK).is_some()
    );
}

#[tokio::test]
async fn changing_or_removing_a_token_frees_it_and_the_same_bot_may_claim_it_again() {
    let relay = Relay::new(true, false);
    let default = SupervisorId::default();
    let work = relay.work.clone();
    let old = [("SLACK_BOT_TOKEN", "xoxb-old")];
    let new = [("SLACK_BOT_TOKEN", "xoxb-new")];
    relay.arm(relay.check(&default, &old)).await;
    assert!(relay
        .arm(relay.check(&default, &old))
        .await
        .all()
        .is_empty());
    relay.arm(relay.check(&default, &new)).await;
    assert!(relay.arm(relay.check(&work, &old)).await.all().is_empty());
    relay.arm(relay.check(&default, &[])).await;
    assert!(relay.arm(relay.check(&work, &new)).await.all().is_empty());
}

#[tokio::test]
async fn no_raw_token_reaches_the_relay_or_the_claims_file() {
    let relay = Relay::new(true, false);
    let default = SupervisorId::default();
    let check = relay.check(&default, SLACK_PAIR);
    let cache = check.cache.clone();
    relay.arm(check).await;
    let sent = relay.sent.lock().join("\n");
    assert!(sent.contains(&sha256_hex(SLACK_APP)), "{sent}");
    let stored = std::fs::read_to_string(cache).unwrap();
    for raw in [SLACK_APP, SLACK_BOT] {
        assert!(!sent.contains(raw) && !stored.contains(raw));
    }
}

#[tokio::test]
async fn an_unreachable_relay_opens_only_the_last_confirmed_tokens_until_it_answers() {
    let relay = Relay::new(true, false);
    let default = SupervisorId::default();
    relay.arm(relay.check(&default, SLACK_PAIR)).await;
    relay.set_reachable(false);

    let same = relay.check(&default, SLACK_PAIR);
    let cached = same.cached().await;
    assert!(withheld(&default, &same.tokens, &Claim::Unreachable, &cached).is_empty());

    let changed = relay.check(&default, &[("SLACK_BOT_TOKEN", "xoxb-unconfirmed")]);
    let gate: &'static ChatGate = Box::leak(Box::default());
    let transport: Arc<dyn LeaseTransport> = relay.clone();
    let (_published, changes) = watch::channel(0);
    let (started, mut opened) = tokio::sync::mpsc::channel::<()>(1);
    gate.set(withheld(
        &default,
        &changed.tokens,
        &Claim::Unreachable,
        &cached,
    ));
    assert_eq!(
        gate.withheld(chat_gate::SLACK).unwrap().code,
        "CHAT_TOKEN_UNCONFIRMED"
    );
    let mut unanswered = relay.unanswered.subscribe();
    let enforcing = tokio::spawn(changed.enforce(gate, move || Some(transport.clone()), changes));
    let waiting = tokio::spawn(gate.run_while_open(chat_gate::SLACK, async move {
        started.send(()).await.unwrap();
    }));
    tokio::time::timeout(BOUND, unanswered.wait_for(|calls| *calls > 0))
        .await
        .unwrap()
        .unwrap();
    assert!(opened.try_recv().is_err(), "ran while unconfirmed");
    relay.set_reachable(true);
    tokio::time::timeout(BOUND, opened.recv())
        .await
        .expect("opens once the relay answers")
        .unwrap();
    tokio::time::timeout(BOUND, enforcing)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(BOUND, waiting).await.unwrap().unwrap();
}

#[tokio::test]
async fn a_relay_without_the_registry_keeps_default_working_and_refuses_other_bots() {
    let relay = Relay::new(false, false);
    let default = SupervisorId::default();
    let check = relay.check(&default, SLACK_PAIR);
    let cache = check.cache.clone();
    assert!(relay.arm(check).await.all().is_empty());
    assert!(!read_cache(&cache).is_empty());

    let work = relay.check(&relay.work, SLACK_PAIR);
    assert_eq!(
        withheld(&work.bot, &work.tokens, &Claim::NoRegistry, &Vec::new())[chat_gate::SLACK].code,
        "CHAT_TOKEN_UNCONFIRMED"
    );
}

#[tokio::test]
async fn saving_a_telegram_token_another_bot_uses_is_refused_and_another_is_accepted() {
    let relay = Relay::new(true, false);
    let default = SupervisorId::default();
    let token = [("FERRYX_HUB_TELEGRAM_TOKEN", "1:shared-telegram")];
    relay.arm(relay.check(&default, &token)).await;
    let transport = || -> Transport { Some(relay.clone()) };

    let refused = save(
        relay.check(&relay.work, &[]),
        transport(),
        Some(sha256_hex("1:shared-telegram")),
    )
    .await
    .to_string();
    let refusal = super::super::telegram_claim_refusal(Some(&refused))
        .unwrap()
        .expect("refused");
    assert!(refusal.contains("CHAT_TOKEN_IN_USE") && refusal.contains("(default)"));

    let accepted = save(
        relay.check(&relay.work, &[]),
        transport(),
        Some(sha256_hex("2:other-telegram")),
    )
    .await
    .to_string();
    assert_eq!(
        super::super::telegram_claim_refusal(Some(&accepted)),
        Ok(None)
    );
}
