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

/// One bot's tokens and its home. Everything a round reads comes from here, never from the bot
/// that is active in the process by then.
#[derive(Clone)]
struct Check {
    bot: SupervisorId,
    home: PathBuf,
    lookup: Lookup,
    /// Whether this machine still hosts the bot. A round stops as soon as it does not.
    hosted: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl Check {
    fn withheld(&self, code: &'static str, message: String, tokens: &[Claim]) -> Withheld {
        Withheld {
            code,
            message,
            bot: self.bot.clone(),
            tokens: tokens.to_vec(),
            borrowed: None,
        }
    }

    /// Whether the gate hands `token` out while `claims` is the bot's file.
    fn usable(&self, claims: &Claims, token: &Claim) -> bool {
        (claims.unchecked && self.bot.is_default()) || claims.tokens.contains(token)
    }
}

async fn lock(home: PathBuf) -> Option<std::fs::File> {
    tokio::task::spawn_blocking(move || chat_gate::lock_claims(&home))
        .await
        .ok()?
        .map_err(|error| tracing::warn!(%error, "the chat token claims were not locked"))
        .ok()
}

/// Whether the claims were saved.
fn store(home: &Path, claims: &Claims) -> bool {
    chat_gate::store_claims(home, claims)
        .map_err(|error| tracing::warn!(%error, "the confirmed chat token claims were not saved"))
        .is_ok()
}

/// What a round decides from: the bot's configured tokens and its confirmed claims.
fn view(check: &Check) -> (Vec<Vec<Claim>>, Claims) {
    (
        configured(&*check.lookup),
        chat_gate::load_claims(&check.home),
    )
}

/// Ends a round that could not lock or write the claims file: a refusal the file may still
/// contradict stands, and every other configured token it does not confirm says why.
fn publish_unrecorded(
    check: &Check,
    gate: &ChatGate,
    mut reasons: BTreeMap<&'static str, Withheld>,
) {
    let (groups, confirmed) = view(check);
    for token in groups.iter().flatten() {
        let Some(platform) = platform_name(&token.platform) else {
            continue;
        };
        if let Some(refused) = gate.refusal(&check.bot, token) {
            reasons.entry(platform).or_insert(refused);
        } else if !check.usable(&confirmed, token) {
            let message = format!(
                "{}: the token claims file of bot '{}' could not be locked or written; its {platform} token is not used until it can",
                chat_gate::CHAT_TOKEN_UNCONFIRMED,
                check.bot
            );
            let token = std::slice::from_ref(token);
            reasons.entry(platform).or_insert_with(|| {
                check.withheld(chat_gate::CHAT_TOKEN_UNCONFIRMED, message, token)
            });
        }
    }
    gate.publish(reasons);
}

/// Claims the bot's configured and rejected tokens and records what the relay confirmed. The
/// claims lock is never held across a relay call, so a save is not kept waiting: the lock is
/// taken again before writing, and a save that landed meanwhile wins. Once the machine hosts
/// another bot, the round claims, writes, publishes and releases nothing more.
async fn round(check: &Check, gate: &ChatGate, transport: &Transport) {
    let ask_again = || {
        gate.forget_wanted();
        gate.wake();
    };
    let switched = || {
        let switched = !(check.hosted)();
        if switched {
            ask_again();
        }
        switched
    };
    // The empty claim only asks the relay for a revision, the bound of this round's release. It
    // comes before the view: a save holds the lock from its claim to its file, so the view has
    // every claim this machine made up to the bound; a later claim, from any machine, is above.
    let opened = claim(transport, &check.bot, &[], None).await;
    let held = lock(check.home.clone()).await;
    if switched() {
        return;
    }
    let Some(held) = held else {
        return publish_unrecorded(check, gate, BTreeMap::new());
    };
    let seen = view(check);
    drop(held);
    let (own, mut confirmed) = seen.clone();
    if matches!(opened, Answer::Ok(_)) {
        // The relay has a registry now, so what an older one left unchecked is not confirmed.
        confirmed.unchecked = false;
    }
    let mut groups: Vec<_> = own.into_iter().map(|group| (None, group)).collect();
    for (name, wanted) in gate.take_wanted(&check.bot) {
        // The bot's own token replaces a borrowed one.
        if (check.lookup)(&name).is_none() {
            groups.push((Some(name), vec![wanted]));
        }
    }
    // Without a registry `default` is the account's only bot, so nothing of it is withheld.
    let only_bot = matches!(opened, Answer::NoRegistry) && check.bot.is_default();
    let mut kept = Vec::new();
    let mut reasons = BTreeMap::new();
    let mut unanswered = false;
    for (borrowed, group) in groups.iter().filter(|_| !only_bot) {
        let Some(platform) = group.first().and_then(|t| platform_name(&t.platform)) else {
            continue;
        };
        if switched() {
            return;
        }
        // A relay that did not answer the first call is not waited for once per platform.
        let answer = match opened {
            Answer::Ok(_) => claim(transport, &check.bot, group, None).await,
            _ => Answer::Unreachable,
        };
        match answer {
            Answer::Ok(_) => kept.extend(group.iter().cloned()),
            Answer::InUse(conflict) => {
                let message = in_use(&conflict);
                let mut withheld = check.withheld(chat_gate::CHAT_TOKEN_IN_USE, message, group);
                withheld.borrowed = borrowed.clone();
                reasons.insert(platform, withheld);
            }
            Answer::NoRegistry | Answer::Unreachable => {
                unanswered = true;
                // No answer does not take an earlier refusal back.
                let refused = group.iter().find_map(|t| gate.refusal(&check.bot, t));
                if let Some(refused) = refused {
                    reasons.insert(platform, refused);
                    continue;
                }
                let usable = group.iter().filter(|t| check.usable(&confirmed, t));
                let before = kept.len();
                kept.extend(usable.cloned());
                if kept.len() - before < group.len() {
                    reasons.entry(platform).or_insert_with(|| {
                        let message = unconfirmed(platform, &check.bot);
                        let code = chat_gate::CHAT_TOKEN_UNCONFIRMED;
                        let mut withheld = check.withheld(code, message, group);
                        withheld.borrowed = borrowed.clone();
                        withheld
                    });
                }
            }
        }
    }
    let held = lock(check.home.clone()).await;
    if switched() {
        return;
    }
    let Some(held) = held else {
        return publish_unrecorded(check, gate, reasons);
    };
    if view(check) != seen {
        return ask_again();
    }
    // A refusal is recorded even when another platform got no answer; what that platform had
    // stays usable.
    let claims = match opened {
        Answer::Ok(_) => Some(Claims {
            unchecked: false,
            tokens: kept.clone(),
        }),
        _ if only_bot => Some(Claims {
            unchecked: true,
            tokens: confirmed.tokens,
        }),
        _ => None,
    };
    let recorded = claims.map_or(true, |claims| store(&check.home, &claims));
    drop(held);
    if !recorded {
        return publish_unrecorded(check, gate, reasons);
    }
    gate.publish(reasons);
    let Answer::Ok(Some(bound)) = opened else {
        return;
    };
    if unanswered {
        return;
    }
    // The holder's other claims are freed only once nothing here uses them any more.
    let stopped = tokio::time::timeout(SEND_WAIT, gate.stopped_using(&kept)).await;
    if stopped.is_ok() && !switched() {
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
/// serves the hub calls it, the daemon by setting its hosted bot. A record that cannot be read
/// still means enrolled. Unit tests never read the machine's real enrollment.
pub(super) fn install_enrollment() {
    if !cfg!(test) || std::env::var_os(WIRING_CHILD).is_some() {
        chat_gate::install_enrollment(|| {
            crate::account::enroll_client::enrollment_record_path()
                .is_some_and(|path| path.try_exists().unwrap_or(true))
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
    let home = ferryx_hub::config::secret_home_for(&bot)?;
    let (reads, hosts) = (bot.clone(), bot.clone());
    Some(Check {
        home: ferryx_hub::supervisor_home::supervisor_home_in(&home, &bot),
        lookup: Arc::new(move |name| ferryx_hub::config::configured_secret_for(name, &reads)),
        hosted: Arc::new(move || super::hosted_bot().as_ref() == Some(&hosts)),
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

/// Starts the token checks of the bot this machine hosts now, ending those of the bot before it:
/// one claim round before the hub's first send, then [`follow`] on every lease role, so a
/// standby's tokens are confirmed when it takes the lease. Opening a hub calls it; a bot switch
/// (or its rollback) that opens none calls it once the hosted bot is set. With no hosted bot it
/// only clears what the previous one left.
pub(super) async fn start(remote: Arc<RemoteGatewayState>) {
    static TASK: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>> =
        tokio::sync::Mutex::const_new(None);
    let mut task = TASK.lock().await;
    if let Some(previous) = task.take() {
        previous.abort();
        // Waited for, so it publishes nothing after the new bot's first round.
        let _ = previous.await;
    }
    chat_gate::gate().forget_wanted();
    chat_gate::gate().publish(BTreeMap::new());
    let published = super::RELAY_PUBLISHED.subscribe();
    if let Some(check) = hosted_check() {
        let first = relay_transport(&remote);
        let _ = tokio::time::timeout(SEND_WAIT, round(&check, chat_gate::gate(), &first)).await;
    }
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

/// Why a send on `platform` cannot go out, after waiting while its token is only unanswered.
async fn settle_with(
    gate: &ChatGate,
    platform: &str,
    read: impl Fn(&str) -> Option<String>,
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
                if reason.code == chat_gate::CHAT_TOKEN_IN_USE && reason.is_current(&read) {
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
    let bot = super::hosted_bot_or_default();
    settle_with(
        chat_gate::gate(),
        platform,
        |name| ferryx_hub::config::configured_secret_for(name, &bot),
        || {
            names.iter().any(|name| {
                ferryx_hub::config::configured_secret_for(name, &bot).is_some()
                    && ferryx_hub::config::usable_secret_for(name, &bot).is_none()
            })
        },
        &bot,
        SEND_WAIT,
    )
    .await
}

/// The refusals one fresh claim round leaves, for a command that has to report them.
async fn reasons_after_round(gate: &ChatGate, read: Lookup, bound: Duration) -> Vec<String> {
    let mut rounds = gate.subscribe_rounds();
    rounds.borrow_and_update();
    gate.wake();
    let _ = tokio::time::timeout(bound, rounds.changed()).await;
    gate.all()
        .into_iter()
        .filter(|withheld| withheld.is_current(&*read))
        .map(|withheld| withheld.message)
        .collect()
}

pub(super) async fn start_warnings() -> Vec<String> {
    let Some(check) = hosted_check() else {
        return Vec::new();
    };
    reasons_after_round(chat_gate::gate(), check.lookup, START_WAIT).await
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
        Answer::NoRegistry if bot.is_default() => json!({"status": "ok", "unchecked": true}),
        Answer::NoRegistry | Answer::Unreachable => not_asked(),
    }
}

/// Nobody confirmed the token: it is saved, and used only once the relay confirms it.
fn not_asked() -> Value {
    json!({
        "status": "unconfirmed",
        "code": chat_gate::CHAT_TOKEN_UNCONFIRMED,
    })
}

/// The daemon's answer to `SupervisorChatToken` for the bot the request was admitted for:
/// `sha256` is the token about to be saved, `None` says one was removed. "ok" to a hash is
/// always the relay's answer, whatever this process knows of the enrollment or the hub.
pub(crate) async fn chat_token_request(
    remote: &RemoteGatewayState,
    sha256: Option<String>,
) -> Value {
    let Some(bot) = super::hosted_bot() else {
        return not_asked();
    };
    if super::admitted_bot().is_some_and(|admitted| admitted != bot) {
        return not_asked();
    }
    match sha256 {
        Some(sha256) => {
            let answer = claim_saved(&bot, &relay_transport(remote), sha256).await;
            // The round after the save drops what was said about the token before it.
            chat_gate::gate().wake();
            answer
        }
        None => {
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

/// What came back for the hash of a token about to be saved.
pub(super) enum Asked {
    Confirmed,
    /// The relay has no bot registry: usable by `default`, but not confirmed.
    Unchecked,
    /// Why nothing is stored.
    Refused(String),
    Unanswered,
}

/// Saves a Telegram token for `bot`. `ask` claims its hash; a refusal changes nothing.
pub(super) fn save_telegram(
    token: &str,
    home: &Path,
    bot: &SupervisorId,
    checked: bool,
    ask: impl FnOnce(String) -> Asked,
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
    let mut claims = chat_gate::load_claims(&bot_home);
    match ask(sha256.clone()) {
        Asked::Refused(refusal) => return Err(format!("{refusal}; nothing was stored")),
        Asked::Unanswered => return write().map(Saved::Inactive),
        Asked::Confirmed => claims.tokens.push(Claim::new(chat_gate::TELEGRAM, sha256)),
        Asked::Unchecked => claims.unchecked = true,
    }
    chat_gate::store_claims(&bot_home, &claims).map_err(|error| error.to_string())?;
    write().map(Saved::Active)
}

/// The daemon's reply to a `SupervisorChatToken` with a hash.
pub(super) fn read_answer(reply: &Value) -> Asked {
    match reply["status"].as_str() {
        Some("ok") if reply["unchecked"] == true => Asked::Unchecked,
        Some("ok") => Asked::Confirmed,
        Some("failed") if reply["code"] == chat_gate::CHAT_TOKEN_IN_USE => {
            let error = reply["error"].as_str();
            Asked::Refused(error.unwrap_or(chat_gate::CHAT_TOKEN_IN_USE).to_owned())
        }
        _ => Asked::Unanswered,
    }
}

#[cfg(test)]
#[path = "chat_tokens_tests.rs"]
pub(super) mod tests;
