//! Chat token uniqueness per bot (D4). This is the only writer of the relay claims and of the
//! bot's confirmed-claims file, which [`ferryx_hub::chat_gate`] reads at every token use. Only
//! SHA-256 hashes are sent. Claims are additive; the relay frees the others only for the
//! machine holding the bot's lease, after its connectors stopped using them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ferryx_hub::chat_gate::{self, ChatGate, Claim, Claims, Withheld};
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::usage::sha256_hex;
use serde_json::{json, Value};

use crate::daemon::supervisor_lease_client::LeaseTransport;
use crate::remote::protocol::{
    SupervisorBotOutcome, SupervisorBotRequest, SupervisorTokenClaim, SupervisorTokenConflict,
    SupervisorTokenFingerprint,
};
use crate::remote::relay_client::LeaseCallError;
use crate::remote::state::RemoteGatewayState;

/// How often the daemon claims again without being asked: it notices a removed token, an
/// answer that was missed and a token another bot has freed.
const RECLAIM_EVERY: Duration = Duration::from_secs(30);
/// How long a send waits for the first answer about its token.
const SEND_WAIT: Duration = Duration::from_secs(20);
/// How long `hub start` waits to report a refusal (the control reply has 5 s).
const START_WAIT: Duration = Duration::from_secs(3);

type Transport = Option<Arc<dyn LeaseTransport>>;

/// Set in the child process a wiring test runs in.
pub(super) const WIRING_CHILD: &str = "FERRYX_CHAT_WIRING_CHILD";
/// The relay a wiring test's child process stands in for the enrolled one.
#[cfg(test)]
pub(super) static TEST_TRANSPORT: parking_lot::Mutex<Option<Arc<dyn LeaseTransport>>> =
    parking_lot::Mutex::new(None);
type Lookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

const SECRETS: [(&str, &[&str]); 3] = [
    (chat_gate::SLACK, &["SLACK_APP_TOKEN", "SLACK_BOT_TOKEN"]),
    (chat_gate::DISCORD, &["DISCORD_BOT_TOKEN", "DISCORD_TOKEN"]),
    (chat_gate::TELEGRAM, &["FERRYX_HUB_TELEGRAM_TOKEN"]),
];

/// The hashes of the chat tokens `lookup` resolves, as the connectors would read them,
/// grouped by platform: a platform's tokens are claimed together.
fn configured(lookup: &dyn Fn(&str) -> Option<String>) -> Vec<Vec<Claim>> {
    SECRETS
        .iter()
        .filter_map(|(platform, names)| {
            let mut tokens: Vec<Option<String>> = names.iter().map(|name| lookup(name)).collect();
            if *platform == chat_gate::DISCORD {
                // The second name is only an alias of the first.
                tokens = vec![tokens.into_iter().flatten().next()];
            }
            let claims: Vec<Claim> = tokens
                .into_iter()
                .flatten()
                .map(|token| Claim::new(platform, sha256_hex(&token)))
                .collect();
            (!claims.is_empty()).then_some(claims)
        })
        .collect()
}

enum Answer {
    /// The claim's revision; a relay that does not number its claims sends none.
    Ok(Option<u64>),
    InUse(SupervisorTokenConflict),
    /// The relay has no bot registry, so the account has no bot but `default`.
    NoRegistry,
    Unreachable,
}

/// Adds `tokens` to the bot's claims. With a revision, the relay then frees the bot's other
/// claims made at or before it.
async fn claim(
    transport: &Transport,
    bot: &SupervisorId,
    tokens: &[Claim],
    release_before_revision: Option<u64>,
) -> Answer {
    let Some(transport) = transport else {
        return Answer::Unreachable;
    };
    let request_id = format!("chat-tokens-{}", uuid::Uuid::new_v4());
    let request = SupervisorBotRequest::SupervisorTokenClaim(SupervisorTokenClaim {
        request_id: request_id.clone(),
        supervisor_id: bot.as_str().to_owned(),
        fingerprints: tokens
            .iter()
            .map(|token| SupervisorTokenFingerprint {
                platform: token.platform.clone(),
                sha256: token.sha256.clone(),
            })
            .collect(),
        replace: release_before_revision.is_some(),
        release_before_revision,
    });
    let ack = match transport.bot_call(request).await {
        Ok(ack) if ack.request_id == request_id => ack,
        Err(LeaseCallError::Unsupported) => return Answer::NoRegistry,
        Ok(_) | Err(_) => return Answer::Unreachable,
    };
    match (ack.outcome, ack.conflict) {
        (SupervisorBotOutcome::Ok, _) => Answer::Ok(ack.claim_revision),
        (SupervisorBotOutcome::Refused, Some(conflict)) => Answer::InUse(conflict),
        _ => {
            tracing::warn!(
                code = ack.reason_code.as_deref().unwrap_or("unknown"),
                "the relay did not take the chat token claim"
            );
            Answer::Unreachable
        }
    }
}

fn in_use(conflict: &SupervisorTokenConflict) -> String {
    format!(
        "{}: the {} token is already used by bot '{}' ({})",
        chat_gate::CHAT_TOKEN_IN_USE,
        conflict.platform,
        conflict.name,
        conflict.supervisor_id
    )
}

fn unconfirmed(platform: &str, bot: &SupervisorId) -> String {
    format!(
        "{}: the relay has not confirmed that no other bot uses the {platform} token of bot '{bot}'; it is not used until it does",
        chat_gate::CHAT_TOKEN_UNCONFIRMED
    )
}

fn platform_name(platform: &str) -> Option<&'static str> {
    SECRETS
        .iter()
        .map(|(name, _)| *name)
        .find(|name| *name == platform)
}

/// One bot's tokens and its home.
#[derive(Clone)]
struct Check {
    bot: SupervisorId,
    home: PathBuf,
    lookup: Lookup,
}

async fn lock(home: PathBuf) -> Option<std::fs::File> {
    tokio::task::spawn_blocking(move || chat_gate::lock_claims(&home))
        .await
        .ok()?
        .map_err(|error| tracing::warn!(%error, "the chat token claims were not locked"))
        .ok()
}

fn store(home: &Path, claims: &Claims) {
    if let Err(error) = chat_gate::store_claims(home, claims) {
        tracing::warn!(%error, "the confirmed chat token claims were not saved");
    }
}

/// What a round decides from: the bot's configured tokens and its confirmed claims.
fn view(check: &Check) -> (Vec<Vec<Claim>>, Claims) {
    (
        configured(&*check.lookup),
        chat_gate::load_claims(&check.home),
    )
}

/// Claims the bot's configured and rejected tokens and records what the relay confirmed. The
/// claims lock is never held across a relay call, so a save is not kept waiting: the lock is
/// taken again before writing, and a save that landed meanwhile wins.
async fn round(check: &Check, gate: &ChatGate, transport: &Transport) {
    // The empty claim only asks the relay for a revision, the bound of this round's release. It
    // comes before the view: a save holds the lock from its claim to its file, so the view has
    // every claim this machine made up to the bound; a later claim, from any machine, is above.
    let opened = claim(transport, &check.bot, &[], None).await;
    let Some(held) = lock(check.home.clone()).await else {
        return;
    };
    let seen = view(check);
    drop(held);
    let (mut groups, confirmed) = seen.clone();
    for wanted in gate.take_wanted(&check.bot) {
        if !groups.iter().flatten().any(|token| *token == wanted) {
            groups.push(vec![wanted]);
        }
    }
    let mut kept = Vec::new();
    let mut reasons = BTreeMap::new();
    let mut no_registry = false;
    let mut unreachable = false;
    for group in &groups {
        let Some(platform) = group.first().and_then(|t| platform_name(&t.platform)) else {
            continue;
        };
        // A relay that did not answer the first call is not waited for once per platform.
        let answer = match opened {
            Answer::Ok(_) => claim(transport, &check.bot, group, None).await,
            Answer::NoRegistry => Answer::NoRegistry,
            Answer::InUse(_) | Answer::Unreachable => Answer::Unreachable,
        };
        let withheld = match answer {
            Answer::Ok(_) => {
                kept.extend(group.iter().cloned());
                None
            }
            Answer::InUse(conflict) => Some(Withheld {
                code: chat_gate::CHAT_TOKEN_IN_USE,
                message: in_use(&conflict),
            }),
            Answer::NoRegistry => {
                no_registry = true;
                (!check.bot.is_default()).then(|| Withheld {
                    code: chat_gate::CHAT_TOKEN_UNCONFIRMED,
                    message: unconfirmed(platform, &check.bot),
                })
            }
            Answer::Unreachable => {
                unreachable = true;
                group
                    .iter()
                    .any(|token| !confirmed.tokens.contains(token))
                    .then(|| Withheld {
                        code: chat_gate::CHAT_TOKEN_UNCONFIRMED,
                        message: unconfirmed(platform, &check.bot),
                    })
            }
        };
        if let Some(withheld) = withheld {
            reasons.insert(platform, withheld);
        }
    }
    let Some(held) = lock(check.home.clone()).await else {
        return;
    };
    if view(check) != seen {
        gate.forget_wanted();
        gate.wake();
        return;
    }
    if no_registry && check.bot.is_default() {
        store(
            &check.home,
            &Claims {
                unchecked: true,
                tokens: confirmed.tokens,
            },
        );
    }
    if no_registry || unreachable {
        gate.publish(reasons);
        return;
    }
    store(
        &check.home,
        &Claims {
            unchecked: false,
            tokens: kept.clone(),
        },
    );
    drop(held);
    gate.publish(reasons);
    let Answer::Ok(Some(bound)) = opened else {
        return;
    };
    // The holder's other claims are freed only once nothing here uses them any more.
    if tokio::time::timeout(SEND_WAIT, gate.stopped_using(&kept))
        .await
        .is_ok()
    {
        claim(transport, &check.bot, &kept, Some(bound)).await;
    }
}

/// Claims whenever a token is rejected, the relay session changes or [`RECLAIM_EVERY`] passes.
async fn follow(
    check: impl Fn() -> Option<Check>,
    gate: &ChatGate,
    transport: impl Fn() -> Transport,
    mut published: tokio::sync::watch::Receiver<u64>,
) {
    let mut wake = gate.subscribe_wake();
    loop {
        wake.borrow_and_update();
        let current = transport();
        // Subscribed before the claim, so a session that opens meanwhile is not missed.
        let mut session = current.as_ref().map(|t| t.subscribe_capability());
        match check() {
            Some(check) => round(&check, gate, &current).await,
            None => gate.publish(BTreeMap::new()),
        }
        let session_changed = async {
            if let Some(session) = session.as_mut() {
                if session.changed().await.is_ok() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = wake.changed() => {}
            () = session_changed => {}
            Ok(()) = published.changed() => {}
            () = tokio::time::sleep(RECLAIM_EVERY) => gate.forget_wanted(),
        }
    }
}

/// Tells [`ferryx_hub::chat_gate`] how to tell an enrolled machine; every entry point that
/// serves the hub calls it. Unit tests never read the machine's real enrollment.
pub(super) fn install_enrollment() {
    if !cfg!(test) {
        chat_gate::install_enrollment(|| {
            crate::account::enroll_client::load_enrollment_record().is_some()
        });
    }
}

/// The hosted bot's check, `None` when its tokens need no confirmation.
fn hosted_check() -> Option<Check> {
    // A test that opens the hub must not write claims under the developer's home; the wiring
    // tests run in a child process with a home of their own.
    if cfg!(test) && std::env::var_os(WIRING_CHILD).is_none() {
        return None;
    }
    let bot = super::hosted_bot()?;
    if !chat_gate::needs_check(&bot) {
        return None;
    }
    let home = ferryx_hub::config::secret_home()?;
    Some(Check {
        home: ferryx_hub::supervisor_home::supervisor_home_in(&home, &bot),
        lookup: Arc::new(ferryx_hub::config::configured_secret),
        bot,
    })
}

fn relay_transport(remote: &RemoteGatewayState) -> Transport {
    #[cfg(test)]
    if let Some(transport) = TEST_TRANSPORT.lock().clone() {
        return Some(transport);
    }
    let client = remote.relay_client.read().clone()?;
    Some(Arc::new(client))
}

/// Before the hub's first send: one claim round, then [`follow`] on every lease role (a
/// standby sends cron deliveries too).
pub(super) async fn start(remote: Arc<RemoteGatewayState>) {
    static TASK: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>> =
        parking_lot::Mutex::new(None);
    install_enrollment();
    let published = super::RELAY_PUBLISHED.subscribe();
    if let Some(check) = hosted_check() {
        let first = relay_transport(&remote);
        let _ = tokio::time::timeout(SEND_WAIT, round(&check, chat_gate::gate(), &first)).await;
    }
    let mut task = TASK.lock();
    if task.as_ref().map_or(true, |task| task.is_finished()) {
        let spawned = tokio::spawn(async move {
            follow(
                hosted_check,
                chat_gate::gate(),
                move || relay_transport(&remote),
                published,
            )
            .await;
        });
        super::HUB_TASKS.track(&spawned);
        *task = Some(spawned);
    }
}

/// Why a send on `platform` cannot go out, after waiting while its token is only unanswered.
async fn settle_with(
    gate: &ChatGate,
    platform: &str,
    withheld_now: impl Fn() -> bool,
    bot: &SupervisorId,
    bound: Duration,
) -> Option<String> {
    let mut rounds = gate.subscribe_rounds();
    let answered = async {
        loop {
            rounds.borrow_and_update();
            if !withheld_now() {
                return None;
            }
            if let Some(reason) = gate.withheld(platform) {
                if reason.code == chat_gate::CHAT_TOKEN_IN_USE {
                    return Some(reason.message);
                }
            }
            if rounds.changed().await.is_err() {
                return Some(unconfirmed(platform, bot));
            }
        }
    };
    tokio::time::timeout(bound, answered)
        .await
        .unwrap_or_else(|_| Some(unconfirmed(platform, bot)))
}

pub(super) async fn settle(platform: &'static str) -> Option<String> {
    let names = SECRETS.iter().find(|(name, _)| *name == platform)?.1;
    settle_with(
        chat_gate::gate(),
        platform,
        || {
            names.iter().any(|name| {
                ferryx_hub::config::configured_secret(name).is_some()
                    && ferryx_hub::secret_from_env(name).is_none()
            })
        },
        &super::hosted_bot_or_default(),
        SEND_WAIT,
    )
    .await
}

/// The refusals one fresh claim round leaves, for a command that has to report them.
async fn reasons_after_round(gate: &ChatGate, bound: Duration) -> Vec<String> {
    let mut rounds = gate.subscribe_rounds();
    rounds.borrow_and_update();
    gate.wake();
    let _ = tokio::time::timeout(bound, rounds.changed()).await;
    gate.all().into_iter().map(|w| w.message).collect()
}

pub(super) async fn start_warnings() -> Vec<String> {
    if hosted_check().is_none() {
        return Vec::new();
    }
    reasons_after_round(chat_gate::gate(), START_WAIT).await
}

/// Claims the Telegram token about to be saved. It adds only that claim, so a refusal changes
/// nothing; the saving command records the confirmation itself, under its claims lock.
async fn claim_saved(bot: &SupervisorId, transport: &Transport, sha256: String) -> Value {
    let token = Claim::new(chat_gate::TELEGRAM, sha256);
    match claim(transport, bot, &[token], None).await {
        Answer::Ok(_) => json!({"status": "ok"}),
        Answer::InUse(conflict) => json!({
            "status": "failed",
            "code": chat_gate::CHAT_TOKEN_IN_USE,
            "error": in_use(&conflict),
        }),
        Answer::NoRegistry if bot.is_default() => json!({"status": "ok"}),
        Answer::NoRegistry | Answer::Unreachable => json!({
            "status": "unconfirmed",
            "code": chat_gate::CHAT_TOKEN_UNCONFIRMED,
        }),
    }
}

/// The daemon's answer to `SupervisorChatToken`: `sha256` is the token about to be saved,
/// `None` says one was removed.
pub(crate) async fn chat_token_request(
    remote: &RemoteGatewayState,
    sha256: Option<String>,
) -> Value {
    match (sha256, hosted_check()) {
        (Some(sha256), Some(check)) => {
            claim_saved(&check.bot, &relay_transport(remote), sha256).await
        }
        _ => {
            chat_gate::gate().wake();
            json!({"status": "ok"})
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Saved {
    Active(PathBuf),
    /// Stored, and used only once the relay confirms it.
    Inactive(PathBuf),
}

/// Saves a Telegram token for `bot`. `ask` claims its hash: `Ok(Some)` is a refusal, which
/// changes nothing; `Err` means nobody could answer.
pub(super) fn save_telegram(
    token: &str,
    home: &Path,
    bot: &SupervisorId,
    checked: bool,
    ask: impl FnOnce(String) -> Result<Option<String>, ()>,
) -> Result<Saved, String> {
    let write = || {
        ferryx_hub::config::store_secret_for(
            ferryx_hub::chat::telegram::TOKEN_KEY,
            token,
            home,
            bot,
        )
        .map_err(|error| error.to_string())
    };
    if !checked {
        return write().map(Saved::Active);
    }
    let bot_home = ferryx_hub::supervisor_home::supervisor_home_in(home, bot);
    // Held until the file is written, so a claim round that may release the claim sees the token.
    let _lock = chat_gate::lock_claims(&bot_home).map_err(|error| error.to_string())?;
    let sha256 = sha256_hex(token);
    match ask(sha256.clone()) {
        Ok(Some(refusal)) => Err(format!("{refusal}; nothing was stored")),
        Ok(None) => {
            let mut claims = chat_gate::load_claims(&bot_home);
            claims.tokens.push(Claim::new(chat_gate::TELEGRAM, sha256));
            chat_gate::store_claims(&bot_home, &claims).map_err(|error| error.to_string())?;
            write().map(Saved::Active)
        }
        Err(()) => write().map(Saved::Inactive),
    }
}

/// `Err` when the daemon did not confirm the claim either way.
pub(super) fn claim_refusal(reply: &Value) -> Result<Option<String>, ()> {
    match reply["status"].as_str() {
        Some("ok") => Ok(None),
        Some("failed") if reply["code"] == chat_gate::CHAT_TOKEN_IN_USE => Ok(Some(
            reply["error"]
                .as_str()
                .unwrap_or(chat_gate::CHAT_TOKEN_IN_USE)
                .to_owned(),
        )),
        _ => Err(()),
    }
}

#[cfg(test)]
#[path = "chat_tokens_tests.rs"]
pub(super) mod tests;
