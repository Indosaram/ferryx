use super::*;
use ferryx_account::store::{AccountStore, MachineRecord, UserRecord};
use ferryx_account::supervisor_bots::{self as bots, BotError};
use ferryx_account::supervisor_lease::{self as lease, lease_transaction};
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
    /// The platform whose claims get no answer while the others do.
    cut: Mutex<Option<&'static str>>,
    registry: bool,
    session: watch::Sender<Option<bool>>,
    sent: Mutex<Vec<String>>,
    hold: Mutex<Option<Hold>>,
}

/// Parks the next claim `on` picks: it reports that it arrived, then waits to be let through.
struct Hold {
    on: fn(&SupervisorTokenClaim) -> bool,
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

    pub(in crate::hub_runtime) fn set_reachable(&self, reachable: bool) {
        *self.reachable.lock() = reachable;
        self.session.send_replace(Some(true));
    }

    /// Runs `round`, and `landing` while the first claim `on` picks is on its way to the relay.
    pub(in crate::hub_runtime) async fn while_parked(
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
    pub(in crate::hub_runtime) fn token_claims_of(&self, bot: &SupervisorId) -> usize {
        let owner = format!("\"supervisorId\":\"{bot}\"");
        let sent = self.sent.lock();
        sent.iter()
            .filter(|request| request.contains(&owner) && request.contains("sha256"))
            .count()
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
            hosted: Arc::new(|| true),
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
                read_answer(&runtime.block_on(claim_saved(&bot, &transport, sha256)))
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
    let refused = work
        .gate
        .withheld(ferryx_hub::chat::slack::PLATFORM)
        .expect("slack refused");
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
    let saving = async {
        let saved = tokio::time::timeout(BOUND, work.save("2:new"))
            .await
            .expect("the save does not wait for the round");
        assert!(matches!(saved, Ok(Saved::Active(_))));
    };
    relay
        .while_parked(|claim| !claim.fingerprints.is_empty(), work.round(), saving)
        .await;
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
    let read = |name: &str| (work.check().lookup)(name);
    let waited = settle_with(
        &work.gate,
        ferryx_hub::chat::slack::PLATFORM,
        read,
        held,
        &work.bot,
        BOUND,
    )
    .await;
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
    let reported = tokio::join!(
        reasons_after_round(&work.gate, work.check().lookup, BOUND),
        async {
            let mut wake = work.gate.subscribe_wake();
            wake.wait_for(|n| *n > 0).await.unwrap();
            work.round().await;
        }
    )
    .0;
    assert!(reported[0].contains("CHAT_TOKEN_IN_USE"), "{reported:?}");
    let read = |name: &str| (work.check().lookup)(name);
    let waited = settle_with(
        &work.gate,
        ferryx_hub::chat::slack::PLATFORM,
        read,
        || true,
        &work.bot,
        BOUND,
    )
    .await;
    assert!(waited.unwrap().contains("(default)"));

    // The refusal is about the old token: a send with its replacement waits for a round.
    work.set(&[(BOT, "xoxb-replacement")]);
    let held = || work.read("slack", "xoxb-replacement").is_none();
    let (waited, ()) = tokio::join!(
        settle_with(
            &work.gate,
            ferryx_hub::chat::slack::PLATFORM,
            read,
            held,
            &work.bot,
            BOUND
        ),
        work.round()
    );
    assert_eq!(waited, None);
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
    // Out of reach, that relay leaves the token in use, so it is not reported as withheld.
    relay.set_reachable(false);
    default.round().await;
    assert!(default.gate.all().is_empty());
    assert!(default.read("slack", "xoxb-shared-secret").is_some());
    relay.set_reachable(true);
    let work = Host::new(&relay, HOLDER, &relay.work, PAIR);
    work.round().await;
    assert_eq!(work.refusal("slack"), Some("CHAT_TOKEN_UNCONFIRMED"));
    assert!(work.read("slack", "xoxb-shared-secret").is_none());
}

#[tokio::test]
async fn a_refused_token_is_withheld_though_another_platform_got_no_answer() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    default.round().await;
    let mut secrets = PAIR.to_vec();
    secrets.push(("DISCORD_BOT_TOKEN", "discord-work"));
    let work = Host::new(&relay, HOLDER, &relay.work, &secrets);
    // Confirmed before the other bot took the Slack tokens.
    let earlier = Claims {
        unchecked: false,
        tokens: configured(&*work.check().lookup).concat(),
    };
    chat_gate::store_claims(&work.bot_home(), &earlier).unwrap();
    assert!(work.read("slack", "xoxb-shared-secret").is_some());

    *relay.cut.lock() = Some(ferryx_hub::chat::discord::PLATFORM);
    work.round().await;
    assert_eq!(work.refusal("slack"), Some("CHAT_TOKEN_IN_USE"));
    assert!(work.read("slack", "xoxb-shared-secret").is_none());
    assert_eq!(work.refusal("discord"), None);
    assert!(work.read("discord", "discord-work").is_some());
}

#[tokio::test]
async fn a_token_replaced_during_a_round_leaves_no_refusal() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    default.round().await;
    let work = Host::new(&relay, HOLDER, &relay.work, PAIR);
    // The old token is rejected and replaced before the round reads what it will claim, so the
    // round goes on, and must not take up the rejected one.
    let replacing = async {
        assert!(work.read("slack", "xoxb-shared-secret").is_none());
        work.set(&[(BOT, "xoxb-work")]);
    };
    relay
        .while_parked(
            |claim| claim.fingerprints.is_empty(),
            work.round(),
            replacing,
        )
        .await;
    assert!(work.gate.all().is_empty());
    assert!(work.read("slack", "xoxb-work").is_some());
}

#[tokio::test]
async fn a_lent_token_stays_claimed_until_it_is_given_back_or_the_bot_has_its_own() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    default.round().await;
    let work = Host::new(&relay, HOLDER, &relay.work, &[]);
    let refused = work.gate.lend(&work.bot, [(BOT, "xoxb-shared-secret")]);
    work.round().await;
    let reason = work.gate.withheld("slack").expect("refused");
    assert_eq!(reason.code, "CHAT_TOKEN_IN_USE");
    let own = |name: &str| (work.check().lookup)(name);
    assert!(work.gate.is_current(&reason, own));
    drop(refused);
    assert!(!work.gate.is_current(&reason, own));

    let loan = work.gate.lend(&work.bot, [(BOT, "xoxb-lent")]);
    for _ in 0..3 {
        work.round().await;
        assert!(work.read("slack", "xoxb-lent").is_some());
    }
    // Another bot on this machine borrows nothing by it.
    assert!(work.gate.lent(&SupervisorId::default(), own).is_empty());
    work.set(&[(BOT, "xoxb-work")]);
    work.round().await;
    assert!(work.read("slack", "xoxb-lent").is_none());
    work.set(&[]);
    work.round().await;
    assert!(work.read("slack", "xoxb-lent").is_some());
    drop(loan);
    work.round().await;
    assert!(work.read("slack", "xoxb-lent").is_none());
}

#[tokio::test]
async fn a_refusal_holds_while_it_cannot_be_recorded() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    default.round().await;
    let work = Host::new(&relay, HOLDER, &relay.work, PAIR);
    let earlier = Claims {
        unchecked: false,
        tokens: configured(&*work.check().lookup).concat(),
    };
    chat_gate::store_claims(&work.bot_home(), &earlier).unwrap();
    // A directory where the file is staged, so it is readable and cannot be replaced.
    let staged = format!("token-claims.tmp-{}", std::process::id());
    std::fs::create_dir(work.bot_home().join(staged)).unwrap();
    work.round().await;
    assert_eq!(chat_gate::load_claims(&work.bot_home()), earlier);
    assert!(work.read("slack", "xoxb-shared-secret").is_none());
    // Nor does a relay that stopped answering take it back.
    relay.set_reachable(false);
    work.round().await;
    assert_eq!(work.refusal("slack"), Some("CHAT_TOKEN_IN_USE"));
    assert!(work.read("slack", "xoxb-shared-secret").is_none());
}

#[tokio::test]
async fn a_token_an_older_relay_left_unchecked_is_not_confirmed_without_an_answer() {
    let old = Relay::new(false);
    let default = Host::new(&old, HOLDER, &SupervisorId::default(), PAIR);
    assert!(matches!(
        default.save("1:saved").await,
        Ok(Saved::Active(_))
    ));
    default.round().await;
    assert!(default.read("telegram", "1:saved").is_some());

    let upgraded = Relay::new(true);
    *upgraded.cut.lock() = Some(ferryx_hub::chat::telegram::PLATFORM);
    let check = default.check();
    round(&check, &default.gate, &upgraded.machine(HOLDER)).await;
    let claims = chat_gate::load_claims(&default.bot_home());
    assert!(!claims.unchecked);
    assert!(claims
        .tokens
        .iter()
        .all(|t| t.platform == ferryx_hub::chat::slack::PLATFORM));
    assert_eq!(default.refusal("telegram"), Some("CHAT_TOKEN_UNCONFIRMED"));
    assert!(default.read("slack", "xoxb-shared-secret").is_some());
}

#[tokio::test]
async fn claims_that_cannot_be_locked_say_why_the_token_is_withheld() {
    let relay = Relay::new(true);
    let default = Host::new(&relay, HOLDER, &SupervisorId::default(), PAIR);
    // A file where the bot's home should be, so there is nowhere to lock.
    std::fs::write(default.home.path().join(".ferryx"), "").unwrap();
    default.round().await;
    let withheld = default
        .gate
        .withheld(ferryx_hub::chat::slack::PLATFORM)
        .expect("a reason");
    assert_eq!(withheld.code, "CHAT_TOKEN_UNCONFIRMED");
    assert!(withheld.message.contains("locked"), "{}", withheld.message);
}

#[tokio::test]
async fn a_save_between_a_rounds_write_and_its_release_keeps_its_claim() {
    let relay = Relay::new(true);
    let holder = Host::new(&relay, HOLDER, &SupervisorId::default(), &[(TG, "1:old")]);
    let saving = async {
        assert!(matches!(holder.save("2:new").await, Ok(Saved::Active(_))));
    };
    relay
        .while_parked(|claim| claim.replace, holder.round(), saving)
        .await;
    assert!(holder.read("telegram", "2:new").is_some());

    let work = Host::new(&relay, HOLDER, &relay.work, &[(TG, "2:new")]);
    work.round().await;
    assert_eq!(work.refusal("telegram"), Some("CHAT_TOKEN_IN_USE"));
}

#[tokio::test]
async fn removing_the_last_token_frees_it_for_another_bot() {
    let relay = Relay::new(true);
    let holder = Host::new(&relay, HOLDER, &SupervisorId::default(), &[(TG, "1:only")]);
    holder.round().await;
    let work = Host::new(&relay, HOLDER, &relay.work, &[(TG, "1:only")]);
    work.round().await;
    assert_eq!(work.refusal("telegram"), Some("CHAT_TOKEN_IN_USE"));

    holder.set(&[]);
    holder.round().await;
    work.round().await;
    assert!(work.gate.all().is_empty());
    assert!(work.read("telegram", "1:only").is_some());
}

#[tokio::test]
async fn a_claim_another_machine_makes_between_two_groups_survives_the_release() {
    let relay = Relay::new(true);
    let bot = SupervisorId::default();
    let holder = Host::new(
        &relay,
        HOLDER,
        &bot,
        &[
            (BOT, "xoxb-holder"),
            ("DISCORD_BOT_TOKEN", "discord-holder"),
        ],
    );
    let standby = Host::new(&relay, STANDBY, &bot, &[]);
    let saving = async {
        assert!(matches!(
            standby.save("1:standby").await,
            Ok(Saved::Active(_))
        ));
    };
    // Slack is claimed by then and Discord is not.
    let discord = |claim: &SupervisorTokenClaim| {
        claim
            .fingerprints
            .iter()
            .any(|token| token.platform == ferryx_hub::chat::discord::PLATFORM)
    };
    relay.while_parked(discord, holder.round(), saving).await;
    let sent = relay.sent.lock().join("\n");
    assert!(sent.contains("replace"), "the round released: {sent}");

    let work = Host::new(&relay, HOLDER, &relay.work, &[(TG, "1:standby")]);
    work.round().await;
    assert_eq!(work.refusal("telegram"), Some("CHAT_TOKEN_IN_USE"));
}
