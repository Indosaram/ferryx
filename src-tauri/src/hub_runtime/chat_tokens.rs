//! Chat token uniqueness per bot (D4). The relay keeps one claim per token across the bots of
//! the account and decides a claim atomically; only SHA-256 hashes of the tokens are sent. A
//! claim replaces the bot's previous set, so a changed or removed token frees its old claim.
//! What the relay last confirmed is kept in the bot's `token-claims.json`, the only tokens a
//! hub uses while the relay cannot be asked.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ferryx_hub::chat_gate::{self, ChatGate, Withheld};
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

const CACHE_FILE: &str = "token-claims.json";
/// How long an unanswered claim waits for a relay change before it is sent again.
const RETRY_AFTER: Duration = Duration::from_secs(30);

type Fingerprints = Vec<SupervisorTokenFingerprint>;
type Transport = Option<Arc<dyn LeaseTransport>>;

fn fingerprint(platform: &str, sha256: String) -> SupervisorTokenFingerprint {
    SupervisorTokenFingerprint {
        platform: platform.to_owned(),
        sha256,
    }
}

/// The hashes of the chat tokens `lookup` resolves, as the connectors would read them.
fn configured_fingerprints(lookup: impl Fn(&str) -> Option<String>) -> Fingerprints {
    [
        (chat_gate::SLACK, lookup("SLACK_APP_TOKEN")),
        (chat_gate::SLACK, lookup("SLACK_BOT_TOKEN")),
        (
            chat_gate::DISCORD,
            lookup("DISCORD_BOT_TOKEN").or_else(|| lookup("DISCORD_TOKEN")),
        ),
        (chat_gate::TELEGRAM, lookup("FERRYX_HUB_TELEGRAM_TOKEN")),
    ]
    .into_iter()
    .filter_map(|(platform, token)| Some(fingerprint(platform, sha256_hex(&token?))))
    .collect()
}

#[derive(Debug)]
enum Claim {
    /// The relay recorded `kept`; `refused` are other bots' tokens.
    Confirmed {
        kept: Fingerprints,
        refused: Vec<SupervisorTokenConflict>,
    },
    /// The relay has no bot registry, so the account has no bot but `default`.
    NoRegistry,
    Unreachable,
}

/// Claims `tokens` for `bot`. A platform whose token another bot uses is left out and the
/// rest is claimed again.
async fn claim(transport: &Transport, bot: &SupervisorId, tokens: &Fingerprints) -> Claim {
    let Some(transport) = transport else {
        return Claim::Unreachable;
    };
    let mut kept = tokens.clone();
    let mut refused = Vec::new();
    loop {
        let request_id = format!("chat-tokens-{}", uuid::Uuid::new_v4());
        let request = SupervisorBotRequest::SupervisorTokenClaim(SupervisorTokenClaim {
            request_id: request_id.clone(),
            supervisor_id: bot.as_str().to_owned(),
            fingerprints: kept.clone(),
        });
        let ack = match transport.bot_call(request).await {
            Ok(ack) if ack.request_id == request_id => ack,
            Err(LeaseCallError::Unsupported) => return Claim::NoRegistry,
            Ok(_) | Err(_) => return Claim::Unreachable,
        };
        match (ack.outcome, ack.conflict) {
            (SupervisorBotOutcome::Ok, _) => return Claim::Confirmed { kept, refused },
            (SupervisorBotOutcome::Refused, Some(conflict))
                if kept.iter().any(|token| token.platform == conflict.platform) =>
            {
                kept.retain(|token| token.platform != conflict.platform);
                refused.push(conflict);
            }
            _ => {
                tracing::warn!(
                    code = ack.reason_code.as_deref().unwrap_or("unknown"),
                    "the relay did not take the chat token claim"
                );
                return Claim::Unreachable;
            }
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

/// The platforms `bot`'s hub must not use after `claim`.
fn withheld(
    bot: &SupervisorId,
    tokens: &Fingerprints,
    claim: &Claim,
    confirmed: &Fingerprints,
) -> BTreeMap<&'static str, Withheld> {
    let mut withheld = BTreeMap::new();
    for token in tokens {
        let Some(platform) = [chat_gate::SLACK, chat_gate::DISCORD, chat_gate::TELEGRAM]
            .into_iter()
            .find(|platform| *platform == token.platform)
        else {
            continue;
        };
        let unconfirmed = match claim {
            Claim::Confirmed { refused, .. } => {
                if let Some(conflict) = refused.iter().find(|c| c.platform == platform) {
                    withheld.insert(
                        platform,
                        Withheld {
                            code: chat_gate::CHAT_TOKEN_IN_USE,
                            message: in_use(conflict),
                        },
                    );
                }
                false
            }
            Claim::NoRegistry => !bot.is_default(),
            Claim::Unreachable => !confirmed.contains(token),
        };
        if unconfirmed {
            withheld.insert(
                platform,
                Withheld {
                    code: chat_gate::CHAT_TOKEN_UNCONFIRMED,
                    message: format!(
                        "{}: the relay has not confirmed that no other bot uses the {platform} token of bot '{bot}'; {platform} chat stays off until it does",
                        chat_gate::CHAT_TOKEN_UNCONFIRMED
                    ),
                },
            );
        }
    }
    withheld
}

fn read_cache(path: &Path) -> Fingerprints {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_cache(path: &Path, tokens: &Fingerprints) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let staged = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&staged)?
        .write_all(&serde_json::to_vec(tokens)?)?;
    std::fs::rename(&staged, path)
}

#[derive(Clone)]
struct Check {
    bot: SupervisorId,
    tokens: Fingerprints,
    cache: PathBuf,
}

impl Check {
    async fn cached(&self) -> Fingerprints {
        let path = self.cache.clone();
        tokio::task::spawn_blocking(move || read_cache(&path))
            .await
            .unwrap_or_default()
    }

    /// Records what the relay said as the last confirmed set.
    async fn remember(&self, claim: &Claim) {
        let confirmed = match claim {
            Claim::Confirmed { kept, .. } => kept.clone(),
            Claim::NoRegistry if self.bot.is_default() => self.tokens.clone(),
            Claim::NoRegistry | Claim::Unreachable => return,
        };
        let path = self.cache.clone();
        let written = tokio::task::spawn_blocking(move || write_cache(&path, &confirmed)).await;
        if !matches!(written, Ok(Ok(()))) {
            tracing::warn!("the confirmed chat token claims were not saved");
        }
    }

    /// Claims until the relay answers, keeping `gate` on the latest answer.
    async fn enforce(
        self,
        gate: &ChatGate,
        transport: impl Fn() -> Transport,
        mut published: tokio::sync::watch::Receiver<u64>,
    ) {
        loop {
            let current = transport();
            // Subscribed before the claim, so a session that opens meanwhile is not missed.
            let mut session = current.as_ref().map(|t| t.subscribe_capability());
            let answer = claim(&current, &self.bot, &self.tokens).await;
            self.remember(&answer).await;
            let state = withheld(&self.bot, &self.tokens, &answer, &self.cached().await);
            for platform in state.values() {
                tracing::warn!(reason = %platform.message, "chat platform withheld");
            }
            gate.set(state);
            let settled = match answer {
                Claim::Confirmed { .. } => true,
                Claim::NoRegistry => self.bot.is_default(),
                Claim::Unreachable => false,
            };
            if settled {
                return;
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
                () = session_changed => {}
                Ok(()) = published.changed() => {}
                () = tokio::time::sleep(RETRY_AFTER) => {}
            }
        }
    }
}

/// The check of the hosted bot's configured tokens, `None` when there is nothing to compare
/// with: `default` on a machine that is not enrolled in an account.
async fn hosted_check() -> Option<Check> {
    let bot = super::hosted_bot_or_default();
    let is_default = bot.is_default();
    tokio::task::spawn_blocking(move || {
        if is_default && crate::account::enroll_client::load_enrollment_record().is_none() {
            return None;
        }
        let home = ferryx_hub::hub_env::home_dir()?;
        Some(Check {
            tokens: configured_fingerprints(ferryx_hub::config::configured_secret),
            cache: ferryx_hub::supervisor_home::supervisor_home_in(&home, &bot).join(CACHE_FILE),
            bot,
        })
    })
    .await
    .unwrap_or_default()
}

fn relay_transport(remote: &RemoteGatewayState) -> Transport {
    let client = remote.relay_client.read().clone()?;
    Some(Arc::new(client))
}

/// Run at every generation start, before any chat connector: opens only the platforms whose
/// tokens were confirmed last time, then asks the relay in the returned task.
pub(super) async fn arm(
    remote: Arc<RemoteGatewayState>,
    published: tokio::sync::watch::Receiver<u64>,
) -> Option<tokio::task::JoinHandle<()>> {
    let gate = chat_gate::gate();
    let Some(check) = hosted_check().await else {
        gate.set(BTreeMap::new());
        return None;
    };
    let cached = check.cached().await;
    gate.set(withheld(
        &check.bot,
        &check.tokens,
        &Claim::Unreachable,
        &cached,
    ));
    Some(tokio::spawn(async move {
        check
            .enforce(gate, move || relay_transport(&remote), published)
            .await;
    }))
}

/// Claims the bot's tokens with the Telegram one replaced by `sha256` (unchanged when `None`,
/// after a removal), and answers the CLI.
async fn save(check: Check, transport: Transport, sha256: Option<String>) -> Value {
    let mut check = check;
    if let Some(sha256) = sha256 {
        check.tokens.retain(|t| t.platform != chat_gate::TELEGRAM);
        check.tokens.push(fingerprint(chat_gate::TELEGRAM, sha256));
    }
    let answer = claim(&transport, &check.bot, &check.tokens).await;
    check.remember(&answer).await;
    let unconfirmed = json!({
        "status": "unconfirmed",
        "code": chat_gate::CHAT_TOKEN_UNCONFIRMED,
    });
    match &answer {
        Claim::Confirmed { refused, .. } => {
            match refused.iter().find(|c| c.platform == chat_gate::TELEGRAM) {
                Some(conflict) => json!({
                    "status": "failed",
                    "code": chat_gate::CHAT_TOKEN_IN_USE,
                    "error": in_use(conflict),
                }),
                None => json!({"status": "ok"}),
            }
        }
        Claim::NoRegistry if check.bot.is_default() => json!({"status": "ok"}),
        Claim::NoRegistry | Claim::Unreachable => unconfirmed,
    }
}

/// The control.sock answer to `telegram_token_claim`.
pub(super) async fn save_reply(
    remote: Option<Arc<RemoteGatewayState>>,
    sha256: Option<String>,
) -> Value {
    match hosted_check().await {
        Some(check) => {
            let transport = remote.as_deref().and_then(relay_transport);
            save(check, transport, sha256).await
        }
        None => json!({"status": "ok"}),
    }
}

#[cfg(test)]
#[path = "chat_tokens_tests.rs"]
mod tests;
