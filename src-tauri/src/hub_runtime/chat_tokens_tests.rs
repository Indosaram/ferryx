use super::*;
use crate::account::store::{AccountStore, UserRecord};
use crate::account::supervisor_bots::{self as bots, BotError};
use crate::account::supervisor_lease::{self as lease, lease_transaction};
use crate::remote::protocol::{SupervisorBotAck, SupervisorLeaseAck, SupervisorLeaseRequest};
use parking_lot::Mutex;
use std::collections::HashMap;
use tokio::sync::watch;

const USER: &str = "u1";
const HOLDER: &str = "mach-holder";
const STANDBY: &str = "mach-standby";
const APP: &str = "SLACK_APP_TOKEN";
const BOT: &str = "SLACK_BOT_TOKEN";
const TG: &str = "FERRYX_HUB_TELEGRAM_TOKEN";
const BOUND: Duration = Duration::from_secs(10);

/// The account's claims in a real relay store, so a claim is decided as the relay decides it.
pub(in crate::hub_runtime) struct Relay {
    dir: tempfile::TempDir,
    pub(in crate::hub_runtime) work: SupervisorId,
    reachable: Mutex<bool>,
    registry: bool,
    session: watch::Sender<Option<bool>>,
    sent: Mutex<Vec<String>>,
    hold: Mutex<Option<Hold>>,
}

/// Parks the next claim: it reports that it arrived, then waits to be let through.
struct Hold {
    arrived: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

impl Relay {
    pub(in crate::hub_runtime) fn new(registry: bool) -> Arc<Self> {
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
            registry,
            session: watch::channel(Some(true)).0,
            sent: Mutex::new(Vec::new()),
            hold: Mutex::new(None),
        })
    }

    fn set_reachable(&self, reachable: bool) {
        *self.reachable.lock() = reachable;
        self.session.send_replace(Some(true));
    }

    /// `work` already claims `token`.
    pub(in crate::hub_runtime) fn taken_by_work(&self, platform: &str, token: &str) {
        let fingerprint = SupervisorTokenFingerprint {
            platform: platform.into(),
            sha256: sha256_hex(token),
        };
        lease_transaction(self.dir.path(), |tx| {
            bots::claim_tokens(tx, USER, self.work.as_str(), &[fingerprint], 2)
        })
        .unwrap();
    }

    pub(in crate::hub_runtime) fn machine(self: &Arc<Self>, machine: &'static str) -> Transport {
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
        if !relay.registry {
            return Err(LeaseCallError::Unsupported);
        }
        if !*relay.reachable.lock() {
            return Err(LeaseCallError::NotConnected);
        }
        relay
            .sent
            .lock()
            .push(serde_json::to_string(&request).unwrap());
        let SupervisorBotRequest::SupervisorTokenClaim(claim) = request else {
            panic!("only token claims are sent");
        };
        let hold = relay.hold.lock().take();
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

/// One machine's copy of one bot: its home, its secrets and its gate.
struct Host {
    bot: SupervisorId,
    home: tempfile::TempDir,
    secrets: Arc<Mutex<HashMap<&'static str, String>>>,
    gate: Arc<ChatGate>,
    transport: Transport,
}

impl Host {
    fn new(
        relay: &Arc<Relay>,
        machine: &'static str,
        bot: &SupervisorId,
        secrets: &[(&'static str, &str)],
    ) -> Self {
        let host = Self {
            bot: bot.clone(),
            home: tempfile::tempdir().unwrap(),
            secrets: Arc::default(),
            gate: Arc::default(),
            transport: relay.machine(machine),
        };
        host.set(secrets);
        host
    }

    fn set(&self, secrets: &[(&'static str, &str)]) {
        *self.secrets.lock() = secrets
            .iter()
            .map(|(name, value)| (*name, (*value).to_owned()))
            .collect();
    }

    fn bot_home(&self) -> PathBuf {
        ferryx_hub::supervisor_home::supervisor_home_in(self.home.path(), &self.bot)
    }

    fn check(&self) -> Check {
        let secrets = self.secrets.clone();
        Check {
            bot: self.bot.clone(),
            home: self.bot_home(),
            lookup: Arc::new(move |name| secrets.lock().get(name).cloned()),
        }
    }

    async fn round(&self) {
        tokio::time::timeout(BOUND, round(&self.check(), &self.gate, &self.transport))
            .await
            .expect("the round ends");
    }

    /// What a send on this host would get for `token`.
    fn read(&self, platform: &str, token: &str) -> Option<String> {
        self.gate.admit(
            platform,
            token.to_owned(),
            &self.bot_home(),
            &self.bot,
            true,
        )
    }

    /// `set-token`, its claim answered by this host's daemon.
    async fn save(&self, token: &'static str) -> Result<Saved, String> {
        let (home, bot) = (self.home.path().to_path_buf(), self.bot.clone());
        let (transport, lock) = (self.transport.clone(), self.bot_home());
        let runtime = tokio::runtime::Handle::current();
        let saved = tokio::task::spawn_blocking(move || {
            save_telegram(token, &home, &bot, true, |sha256| {
                // A claim round cannot run between the claim and the file.
                let held = std::fs::File::open(lock.join("token-claims.lock")).unwrap();
                assert!(held.try_lock().is_err(), "saved without the claims lock");
                claim_refusal(&runtime.block_on(claim_saved(&bot, &transport, sha256)))
            })
        })
        .await
        .unwrap();
        if saved.is_ok() {
            self.secrets.lock().insert(TG, token.to_owned());
        }
        saved
    }

    fn stored(&self) -> Option<String> {
        ferryx_hub::config::secret_file_path_for(TG, self.home.path(), &self.bot)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|token| token.trim().to_owned())
    }

    fn refusal(&self, platform: &str) -> Option<&'static str> {
        self.gate.withheld(platform).map(|w| w.code)
    }
}

const PAIR: &[(&str, &str)] = &[(APP, "xapp-shared-secret"), (BOT, "xoxb-shared-secret")];

#[tokio::test]
async fn a_token_another_bot_uses_is_refused_naming_it_and_a_different_one_is_accepted() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    default.round().await;
    assert!(default.read("slack", "xoxb-shared-secret").is_some());

    let work = Host::new(
        &relay,
        HOLDER,
        &relay.work,
        &[(BOT, "xoxb-shared-secret"), (TG, "1:work")],
    );
    work.round().await;
    let refused = work.gate.withheld(chat_gate::SLACK).expect("slack refused");
    assert_eq!(refused.code, "CHAT_TOKEN_IN_USE");
    assert!(refused.message.contains("(default)"), "{}", refused.message);
    assert!(!refused.message.contains("xoxb-shared-secret"));
    assert!(work.read("slack", "xoxb-shared-secret").is_none());
    assert!(work.read("telegram", "1:work").is_some());

    work.set(&[(BOT, "xoxb-work")]);
    work.round().await;
    assert!(work.gate.all().is_empty());
    assert!(work.read("slack", "xoxb-work").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_bots_claiming_one_token_at_once_leave_exactly_one_holding_it() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    let work = Host::new(&relay, HOLDER, &relay.work, PAIR);
    tokio::join!(default.round(), work.round());
    assert_ne!(
        default.read("slack", "xoxb-shared-secret").is_some(),
        work.read("slack", "xoxb-shared-secret").is_some()
    );
}

#[tokio::test]
async fn a_refused_save_changes_nothing_and_an_accepted_one_is_usable_at_once() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), &[(TG, "1:taken")]);
    default.round().await;
    let work = Host::new(&relay, HOLDER, &relay.work, &[]);
    work.save("2:live").await.unwrap();
    work.round().await;
    let before = chat_gate::load_claims(&work.bot_home());

    let refused = work.save("1:taken").await.unwrap_err();
    assert!(refused.contains("CHAT_TOKEN_IN_USE") && refused.contains("(default)"));
    assert_eq!(work.stored().as_deref(), Some("2:live"));
    assert_eq!(chat_gate::load_claims(&work.bot_home()), before);
    // The live token is still claimed at the relay.
    default.set(&[(TG, "2:live")]);
    default.round().await;
    assert_eq!(default.refusal("telegram"), Some("CHAT_TOKEN_IN_USE"));

    assert!(matches!(work.save("3:next").await, Ok(Saved::Active(_))));
    assert!(work.read("telegram", "3:next").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_during_a_pending_round_does_not_wait_and_wins() {
    let relay = Relay::new(true);
    let work = Host::new(&relay, HOLDER, &relay.work, &[(TG, "1:old")]);
    let (arrived, pending) = tokio::sync::oneshot::channel();
    let (release, held) = tokio::sync::oneshot::channel();
    *relay.hold.lock() = Some(Hold {
        arrived,
        release: held,
    });
    let saving = async {
        pending.await.unwrap();
        let saved = tokio::time::timeout(BOUND, work.save("2:new"))
            .await
            .expect("the save does not wait for the round");
        assert!(matches!(saved, Ok(Saved::Active(_))));
        release.send(()).unwrap();
    };
    tokio::join!(work.round(), saving);
    assert!(work.read("telegram", "2:new").is_some());
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), &[(TG, "2:new")]);
    default.round().await;
    assert_eq!(default.refusal("telegram"), Some("CHAT_TOKEN_IN_USE"));
}

#[tokio::test]
async fn a_standby_never_frees_a_token_the_holder_uses() {
    let relay = Relay::new(true);
    let holder = Host::new(&relay, HOLDER, &relay.work, PAIR);
    holder.round().await;
    let standby = Host::new(&relay, STANDBY, &relay.work, &[]);
    standby.save("2:standby").await.unwrap();
    standby.round().await;
    standby.set(&[]);
    standby.round().await;

    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    default.round().await;
    assert_eq!(default.refusal("slack"), Some("CHAT_TOKEN_IN_USE"));
}

#[tokio::test]
async fn the_holder_frees_a_changed_or_removed_token() {
    let relay = Relay::new(true);
    let holder = Host::new(
        &relay,
        HOLDER,
        &SupervisorId::default(),
        &[(BOT, "xoxb-old")],
    );
    let work = Host::new(&relay, HOLDER, &relay.work, &[(BOT, "xoxb-old")]);
    holder.round().await;
    holder.round().await;
    assert!(holder.gate.all().is_empty(), "re-claiming its own token");

    holder.set(&[(BOT, "xoxb-new")]);
    holder.round().await;
    work.round().await;
    assert!(work.gate.all().is_empty());
    holder.set(&[]);
    holder.round().await;
    work.set(&[(BOT, "xoxb-new")]);
    work.round().await;
    assert!(work.gate.all().is_empty());
}

#[tokio::test]
async fn a_round_after_a_save_keeps_the_saved_token_and_an_env_token_stays_claimed() {
    let relay = Relay::new(true);
    let holder = Host::new(&relay, HOLDER, &relay.work, &[(TG, "1:old")]);
    holder.round().await;
    holder.save("2:new").await.unwrap();
    holder.round().await;
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), &[(TG, "2:new")]);
    default.round().await;
    assert_eq!(default.refusal("telegram"), Some("CHAT_TOKEN_IN_USE"));

    // The environment overrides the file: the token in use is not the saved one.
    holder.save("3:file").await.unwrap();
    holder.set(&[(TG, "4:env")]);
    holder.round().await;
    default.set(&[(TG, "4:env")]);
    default.round().await;
    assert_eq!(default.refusal("telegram"), Some("CHAT_TOKEN_IN_USE"));
}

#[tokio::test]
async fn a_token_saved_while_the_relay_is_away_is_inactive_until_confirmed() {
    let relay = Relay::new(true);
    let work = Host::new(&relay, HOLDER, &relay.work, &[]);
    relay.set_reachable(false);
    assert!(matches!(work.save("1:new").await, Ok(Saved::Inactive(_))));
    assert!(work.read("telegram", "1:new").is_none());
    work.round().await;
    assert_eq!(work.refusal("telegram"), Some("CHAT_TOKEN_UNCONFIRMED"));

    relay.set_reachable(true);
    work.round().await;
    assert!(work.read("telegram", "1:new").is_some());
}

#[tokio::test]
async fn a_rejected_token_is_claimed_and_a_waiting_send_goes_on() {
    let relay = Relay::new(true);
    let work = Host::new(&relay, HOLDER, &relay.work, &[(BOT, "xoxb-late")]);
    let (check, transport) = (work.check(), work.transport.clone());
    let (_published, changes) = watch::channel(0);
    let gate = work.gate.clone();
    let mut first_round = gate.subscribe_rounds();
    let following = tokio::spawn({
        let gate = gate.clone();
        async move {
            follow(
                move || Some(check.clone()),
                &gate,
                move || transport.clone(),
                changes,
            )
            .await;
        }
    });
    // Added while running, after the loop's first round read the old value.
    tokio::time::timeout(BOUND, first_round.changed())
        .await
        .unwrap()
        .unwrap();
    work.set(&[(BOT, "xoxb-added")]);
    let held = || work.read("slack", "xoxb-added").is_none();
    let waited = settle_with(&work.gate, chat_gate::SLACK, held, &work.bot, BOUND).await;
    assert_eq!(waited, None);
    following.abort();
}

#[tokio::test]
async fn a_send_and_a_hub_start_report_the_refusal() {
    let relay = Relay::new(true);
    Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR)
        .round()
        .await;
    let work = Host::new(&relay, HOLDER, &relay.work, PAIR);
    let reported = tokio::join!(reasons_after_round(&work.gate, BOUND), async {
        let mut wake = work.gate.subscribe_wake();
        wake.wait_for(|n| *n > 0).await.unwrap();
        work.round().await;
    })
    .0;
    assert!(reported[0].contains("CHAT_TOKEN_IN_USE"), "{reported:?}");
    let waited = settle_with(&work.gate, chat_gate::SLACK, || true, &work.bot, BOUND).await;
    assert!(waited.unwrap().contains("(default)"));
}

#[tokio::test]
async fn no_raw_token_reaches_the_relay_or_the_claims_file() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    default.round().await;
    let sent = relay.sent.lock().join("\n");
    assert!(sent.contains(&sha256_hex("xapp-shared-secret")), "{sent}");
    let stored = std::fs::read_to_string(default.bot_home().join("token-claims.json")).unwrap();
    for (_, raw) in PAIR {
        assert!(!sent.contains(raw) && !stored.contains(raw));
    }
}

#[tokio::test]
async fn an_unreachable_relay_keeps_only_the_confirmed_tokens() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    default.round().await;
    relay.set_reachable(false);
    default.round().await;
    assert!(default.gate.all().is_empty());
    assert!(default.read("slack", "xoxb-shared-secret").is_some());
    assert!(default.read("slack", "xoxb-other").is_none());
}

#[tokio::test]
async fn a_relay_without_the_registry_keeps_default_working_and_refuses_other_bots() {
    let relay = Relay::new(false);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    default.round().await;
    assert!(default.gate.all().is_empty());
    assert!(default.read("slack", "xoxb-added-later").is_some());
    let work = Host::new(&relay, HOLDER, &relay.work, PAIR);
    work.round().await;
    assert_eq!(work.refusal("slack"), Some("CHAT_TOKEN_UNCONFIRMED"));
    assert!(work.read("slack", "xoxb-shared-secret").is_none());
}

#[tokio::test]
async fn a_save_between_round_write_and_release_keeps_its_relay_claim() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), &[(TG, "tg-a")]);
    // Park the `replace=true` release call of `default`'s round.
    // First, `round()` sends one `replace=false` claim for `TG`; we hold the second call
    // (`replace=true`) by arming `hold` once `default` has written `token-claims.json`?
    // Even simpler: use `gate.stopped_using`? `stopped_using` returns immediately when no
    // connector holds a token, so we park the `replace=true` call by having `default` hold
    // `tg-a` until we arm `relay.hold`, then drop the connector's hold.
    let mut connector = default.gate.use_token(chat_gate::TELEGRAM).await;
    assert!(connector.is_none()); // Not yet confirmed.
    drop(connector);

    // Run `round()` while `relay.hold` is armed for the `replace=true` call:
    // 1. Arm `hold` on `Relay`? `Relay::hold` parks the *next* `SupervisorTokenClaim`.
    //    So we arm `hold` after `round()`'s first claim? No, `round()`'s first claim is
    //    `replace=false`, and `round()`'s second claim is `replace=true`.
    //    Let's do it cleanly: let `round()` run its `replace=false` claim, and while
    //    `stopped_using` is waiting on a held token, arm `relay.hold` and release the token!
    let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();

    // First confirm `tg-a` so `use_token` returns `Some` and `stopped_using` blocks on it.
    default.round().await;
    let _using = default
        .gate
        .use_token(chat_gate::TELEGRAM)
        .await
        .expect("tg-a is confirmed");

    // Start a second `round()` on `default`; it will block in `stopped_using` after writing
    // `token-claims.json`.
    let round_task = tokio::spawn({
        let default_gate = default.gate.clone();
        let default_bot = default.bot.clone();
        let default_home = default.bot_home();
        let relay = relay.clone();
        async move {
            let check = Check {
                bot: default_bot,
                home: default_home,
                lookup: Arc::new(|name| (name == TG).then(|| "tg-a".to_string())),
            };
            let transport: Transport = Some(Arc::new(HostTransport {
                relay,
                machine: HOLDER,
            }));
            round(&check, &default_gate, &transport).await;
        }
    });

    // Wait until `round()` has completed its `replace=false` claim, then arm `relay.hold`
    // for the upcoming `replace=true` release and drop `_using` so `round()` proceeds to it.
    tokio::task::yield_now().await;
    *relay.hold.lock() = Some(Hold {
        arrived: arrived_tx,
        release: release_rx,
    });
    drop(_using);

    // Wait until `round()`'s `replace=true` release is parked at the relay.
    tokio::time::timeout(BOUND, arrived_rx)
        .await
        .expect("replace=true release arrived")
        .unwrap();

    // Meanwhile, `set-token` saves a new token `xoxb-b` for `default` on the relay.
    lease_transaction(relay.dir.path(), |tx| {
        bots::claim_tokens(
            tx,
            USER,
            "default",
            &[SupervisorTokenFingerprint {
                platform: chat_gate::SLACK.into(),
                sha256: sha256_hex("xoxb-b"),
            }],
            2,
        )
    })
    .unwrap();

    // Let `round()`'s `replace=true` release proceed.
    let _ = release_tx.send(());
    tokio::time::timeout(BOUND, round_task)
        .await
        .expect("round finished")
        .unwrap();

    // `xoxb-b` must still be claimed by `default`, so `work` claiming it is refused with
    // `CHAT_TOKEN_IN_USE`.
    let work = Host::new(&relay, HOLDER, &relay.work, &[(BOT, "xoxb-b")]);
    work.round().await;
    assert_eq!(work.refusal("slack"), Some("CHAT_TOKEN_IN_USE"));
}
