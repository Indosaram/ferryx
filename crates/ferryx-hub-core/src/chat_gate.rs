//! Which chat tokens this process may use (D4). A token is handed out only when its hash is in
//! the confirmed-claims file of the bot whose secrets it came from, so every process and path
//! (daemon, `ferryx-cli mcp`, cron on a standby, reconnects) gets the same answer. Only the
//! daemon asks the relay and writes what it confirmed; a rejected read asks it to.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::chat::adapter::{adapters, Secret};
use crate::supervisor_home::SupervisorId;
use crate::archive::sha256_hex;

/// Another bot of the account uses the token.
pub const CHAT_TOKEN_IN_USE: &str = "CHAT_TOKEN_IN_USE";
/// The relay has not confirmed that no other bot uses the token.
pub const CHAT_TOKEN_UNCONFIRMED: &str = "CHAT_TOKEN_UNCONFIRMED";

const CLAIMS_FILE: &str = "token-claims.json";
const LOCK_FILE: &str = "token-claims.lock";
/// How long a running connector goes without re-reading its token.
const RECHECK: Duration = Duration::from_secs(5);

/// The one rule for which chat tokens a bot uses: the secrets each messenger of the adapter
/// table declares ([`Secret`]), with its platform.
/// [`crate::config::configured_secret_for`] resolves every name through this.
fn secrets() -> impl Iterator<Item = (&'static str, &'static Secret)> {
    adapters().iter().flat_map(|adapter| {
        adapter
            .secrets()
            .iter()
            .map(move |secret| (adapter.id(), secret))
    })
}

fn secret_entry(name: &str) -> Option<(&'static str, &'static Secret)> {
    secrets().find(|(_, secret)| secret.names.contains(&name))
}

/// The platforms whose tokens are checked.
pub fn platforms() -> impl Iterator<Item = &'static str> {
    adapters()
        .iter()
        .filter(|adapter| !adapter.secrets().is_empty())
        .map(|adapter| adapter.id())
}

/// The declaration of the chat token `name`, `None` for any other secret.
pub fn declared(name: &str) -> Option<&'static Secret> {
    Some(secret_entry(name)?.1)
}

/// The platform whose chat token the secret `name` is, `None` for any other secret.
pub fn platform_of(name: &str) -> Option<&'static str> {
    Some(secret_entry(name)?.0)
}

/// Every name the chat token `name` is read by, in order; `None` for any other secret.
pub fn names_of(name: &str) -> Option<&'static [&'static str]> {
    Some(secret_entry(name)?.1.names)
}

/// The secrets `platform` uses, by their first name.
pub fn secrets_of(platform: &str) -> impl Iterator<Item = &'static str> + '_ {
    secrets()
        .filter(move |(owner, _)| *owner == platform)
        .map(|(_, secret)| secret.names[0])
}

/// One token, as its platform and the SHA-256 of the raw value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Claim {
    pub platform: String,
    pub sha256: String,
}

impl Claim {
    pub fn new(platform: &str, sha256: String) -> Self {
        Self {
            platform: platform.to_owned(),
            sha256,
        }
    }
}

/// What the relay last confirmed for one bot (`token-claims.json` in the bot's home).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// The relay has no bot registry, so `default` is the only bot and its tokens are not
    /// compared with any.
    #[serde(default)]
    pub unchecked: bool,
    #[serde(default)]
    pub tokens: Vec<Claim>,
}

/// A missing or unreadable file confirms nothing.
pub fn load_claims(bot_home: &Path) -> Claims {
    std::fs::read(bot_home.join(CLAIMS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn store_claims(bot_home: &Path, claims: &Claims) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(bot_home)?;
    let path: PathBuf = bot_home.join(CLAIMS_FILE);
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
        .write_all(&serde_json::to_vec(claims)?)?;
    std::fs::rename(&staged, path)
}

/// Held by whoever changes a bot's tokens or claims (the daemon's claim round and a save), so
/// a round never releases a token a save is about to store. Blocking; released on drop.
pub fn lock_claims(bot_home: &Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(bot_home)?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(bot_home.join(LOCK_FILE))?;
    file.lock()?;
    Ok(file)
}

static ENROLLED: OnceLock<fn() -> bool> = OnceLock::new();

/// How this process learns whether the machine is enrolled in an account. Every binary that
/// serves the hub installs it before it reads a token.
pub fn install_enrollment(enrolled: fn() -> bool) {
    let _ = ENROLLED.set(enrolled);
}

/// Whether `bot`'s tokens must be confirmed: always for a bot other than `default`, and for
/// `default` on an enrolled machine.
pub fn needs_check(bot: &SupervisorId) -> bool {
    !bot.is_default() || ENROLLED.get().is_some_and(|enrolled| enrolled())
}

/// Why one platform is withheld. `message` starts with `code` and never quotes a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Withheld {
    pub code: &'static str,
    pub message: String,
    /// The bot and the tokens it is about; it says nothing about any other token.
    pub bot: SupervisorId,
    pub tokens: Vec<Claim>,
}

/// Tokens another machine's checkpoint lends a bot that has none of its own, claimed with the
/// bot's tokens until this is dropped.
pub struct Loan<'a> {
    gate: &'a ChatGate,
    lent: Vec<Lent>,
}

#[derive(Clone, PartialEq, Eq)]
struct Lent {
    bot: SupervisorId,
    name: String,
    claim: Claim,
}

impl Drop for Loan<'_> {
    fn drop(&mut self) {
        let mut held = locked(&self.gate.lent);
        for lent in &self.lent {
            if let Some(at) = held.iter().position(|other| other == lent) {
                held.remove(at);
            }
        }
    }
}

pub struct ChatGate {
    reasons: Mutex<BTreeMap<&'static str, Withheld>>,
    /// The rejected tokens that asked for a claim round already.
    wanted: Mutex<BTreeSet<(SupervisorId, Claim)>>,
    lent: Mutex<Vec<Lent>>,
    /// Bumped to ask the daemon for a claim round.
    wake: watch::Sender<u64>,
    /// Bumped after every claim round.
    rounds: watch::Sender<u64>,
    /// Hashes of the tokens running connectors hold.
    running: watch::Sender<Vec<String>>,
}

impl Default for ChatGate {
    fn default() -> Self {
        Self {
            reasons: Mutex::default(),
            wanted: Mutex::default(),
            lent: Mutex::default(),
            wake: watch::channel(0).0,
            rounds: watch::channel(0).0,
            running: watch::channel(Vec::new()).0,
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Running<'a>(&'a ChatGate, String);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.running.send_modify(|held| {
            if let Some(at) = held.iter().position(|mark| *mark == self.1) {
                held.remove(at);
            }
        });
    }
}

impl ChatGate {
    /// `token` when `bot` may use it, else `None` after asking for a claim round, which reads
    /// the bot's tokens itself.
    pub fn admit(
        &self,
        platform: &str,
        token: String,
        bot_home: &Path,
        bot: &SupervisorId,
        checked: bool,
    ) -> Option<String> {
        if !checked {
            return Some(token);
        }
        let claim = Claim::new(platform, sha256_hex(&token));
        let claims = load_claims(bot_home);
        let confirmed = (claims.unchecked && bot.is_default()) || claims.tokens.contains(&claim);
        // A refusal the claims file could not record still holds.
        if confirmed && self.refusal(bot, &claim).is_none() {
            return Some(token);
        }
        if locked(&self.wanted).insert((bot.clone(), claim)) {
            self.wake();
        }
        None
    }

    /// Lends `bot` the chat tokens among `secrets` (names and values) and asks for a claim round
    /// when one of them was not lent already.
    pub fn lend<'s>(
        &self,
        bot: &SupervisorId,
        secrets: impl IntoIterator<Item = (&'s str, &'s str)>,
    ) -> Loan<'_> {
        let lent: Vec<Lent> = secrets
            .into_iter()
            .filter(|(_, value)| !value.trim().is_empty())
            .filter_map(|(name, value)| {
                Some(Lent {
                    bot: bot.clone(),
                    name: name.to_owned(),
                    claim: Claim::new(platform_of(name)?, sha256_hex(value.trim())),
                })
            })
            .collect();
        let mut held = locked(&self.lent);
        let new = lent.iter().any(|lent| !held.contains(lent));
        held.extend(lent.iter().cloned());
        drop(held);
        if new {
            self.wake();
        }
        Loan { gate: self, lent }
    }

    /// The tokens lent to `bot` in place of one of its own, which `read` gives.
    pub fn lent(&self, bot: &SupervisorId, read: impl Fn(&str) -> Option<String>) -> Vec<Claim> {
        let held = locked(&self.lent).clone();
        let mut claims: Vec<Claim> = held
            .into_iter()
            .filter(|lent| lent.bot == *bot && read(&lent.name).is_none())
            .map(|lent| lent.claim)
            .collect();
        claims.sort();
        claims.dedup();
        claims
    }

    /// The standing refusal of `bot`'s `token`: another bot uses it.
    pub fn refusal(&self, bot: &SupervisorId, token: &Claim) -> Option<Withheld> {
        locked(&self.reasons)
            .values()
            .find(|reason| {
                reason.code == CHAT_TOKEN_IN_USE
                    && reason.bot == *bot
                    && reason.tokens.contains(token)
            })
            .cloned()
    }

    /// Lets every rejected token ask again.
    pub fn forget_wanted(&self) {
        locked(&self.wanted).clear();
    }

    pub fn wake(&self) {
        self.wake.send_modify(|n| *n += 1);
    }

    pub fn subscribe_wake(&self) -> watch::Receiver<u64> {
        self.wake.subscribe()
    }

    pub fn subscribe_rounds(&self) -> watch::Receiver<u64> {
        self.rounds.subscribe()
    }

    /// Ends a claim round with the platforms it withheld.
    pub fn publish(&self, reasons: BTreeMap<&'static str, Withheld>) {
        *locked(&self.reasons) = reasons;
        self.rounds.send_modify(|n| *n += 1);
    }

    pub fn withheld(&self, platform: &str) -> Option<Withheld> {
        locked(&self.reasons).get(platform).cloned()
    }

    /// Whether `reason` is about tokens its bot still uses: its own, which `read` gives, or lent
    /// ones. A replaced token leaves no refusal.
    pub fn is_current(&self, reason: &Withheld, read: impl Fn(&str) -> Option<String>) -> bool {
        let lent = self.lent(&reason.bot, &read);
        reason.tokens.iter().all(|token| {
            lent.contains(token)
                || secrets_of(&token.platform)
                    .filter_map(&read)
                    .any(|value| sha256_hex(&value) == token.sha256)
        })
    }

    pub fn all(&self) -> Vec<Withheld> {
        locked(&self.reasons).values().cloned().collect()
    }

    /// The refusals that still hold for the tokens `read` answers: what a person has to fix now.
    pub fn current(&self, read: impl Fn(&str) -> Option<String> + Copy) -> Vec<Withheld> {
        self.all()
            .into_iter()
            .filter(|reason| self.is_current(reason, read))
            .collect()
    }

    /// Waits until no connector holds a token outside `keep`.
    pub async fn stopped_using(&self, keep: &[Claim]) {
        let mut running = self.running.subscribe();
        let _ = running
            .wait_for(|held| {
                held.iter()
                    .all(|mark| keep.iter().any(|c| c.sha256 == *mark))
            })
            .await;
    }

    /// Runs a connector while `current` answers the token it started with, and starts it again
    /// whenever a token is handed out. Returns when the connector ends by itself.
    pub async fn supervise<F: Future<Output = ()>>(
        &self,
        current: impl Fn() -> Vec<Option<String>>,
        mut run: impl FnMut() -> F,
    ) {
        let mut rounds = self.rounds.subscribe();
        loop {
            rounds.borrow_and_update();
            let tokens = current();
            if tokens.iter().any(Option::is_none) {
                tokio::select! {
                    _ = rounds.changed() => {}
                    () = tokio::time::sleep(RECHECK) => {}
                }
                continue;
            }
            let held: Vec<Running<'_>> = tokens
                .iter()
                .flatten()
                .map(|token| {
                    let mark = sha256_hex(token);
                    self.running.send_modify(|held| held.push(mark.clone()));
                    Running(self, mark)
                })
                .collect();
            let connector = run();
            tokio::pin!(connector);
            loop {
                tokio::select! {
                    // A connector that reconnects before the recheck ends on the changed token.
                    () = &mut connector => {
                        if current() == tokens {
                            return;
                        }
                        break;
                    }
                    _ = rounds.changed() => {}
                    () = tokio::time::sleep(RECHECK) => {}
                }
                if current() != tokens {
                    break;
                }
            }
            drop(held);
        }
    }
}

/// This process's gate.
pub fn gate() -> &'static ChatGate {
    static GATE: std::sync::LazyLock<ChatGate> = std::sync::LazyLock::new(ChatGate::default);
    &GATE
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUND: Duration = Duration::from_secs(10);

    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> Self {
            let name = format!("ferryx-hub-gate-{}", uuid::Uuid::new_v4());
            let path = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn confirm(home: &Path, token: &str) {
        let claims = Claims {
            unchecked: false,
            tokens: vec![Claim::new(crate::chat::slack::PLATFORM, sha256_hex(token))],
        };
        store_claims(home, &claims).unwrap();
    }

    #[test]
    fn a_token_is_handed_out_only_when_confirmed_for_its_bot() {
        let gate = ChatGate::default();
        let work = SupervisorId::parse("work").unwrap();
        let (home, other) = (TempHome::new(), TempHome::new());
        confirm(home.path(), "xoxb-one");
        let admit = |dir: &Path, token: &str| {
            gate.admit(
                crate::chat::slack::PLATFORM,
                token.to_owned(),
                dir,
                &work,
                true,
            )
        };
        assert!(admit(home.path(), "xoxb-one").is_some());
        // Replaced while running, or read from another bot's home.
        assert_eq!(admit(home.path(), "xoxb-two"), None);
        assert_eq!(admit(other.path(), "xoxb-one"), None);
        // Each rejected token asks for a claim round once.
        assert_eq!(admit(other.path(), "xoxb-one"), None);
        assert_eq!(*gate.subscribe_wake().borrow(), 2);
        assert!(gate
            .admit(
                crate::chat::slack::PLATFORM,
                "xoxb-two".into(),
                home.path(),
                &work,
                false
            )
            .is_some());
    }

    #[test]
    fn an_older_relay_opens_default_only() {
        let gate = ChatGate::default();
        let home = TempHome::new();
        let claims = Claims {
            unchecked: true,
            tokens: Vec::new(),
        };
        store_claims(home.path(), &claims).unwrap();
        let admit = |bot: &SupervisorId| {
            gate.admit(
                crate::chat::slack::PLATFORM,
                "xoxb".into(),
                home.path(),
                bot,
                true,
            )
        };
        assert!(admit(&SupervisorId::default()).is_some());
        assert!(admit(&SupervisorId::parse("work").unwrap()).is_none());
    }

    #[tokio::test]
    async fn a_connector_that_ends_on_a_changed_token_starts_again_when_it_is_confirmed() {
        let gate = ChatGate::default();
        let token = Mutex::new(Some("one".to_owned()));
        let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
        let supervised = gate.supervise(
            || vec![locked(&token).clone()],
            || {
                started.send(()).unwrap();
                // The reconnect that finds the new token unconfirmed.
                let first = locked(&token).as_deref() == Some("one");
                if first {
                    *locked(&token) = None;
                }
                async move {
                    if !first {
                        std::future::pending::<()>().await;
                    }
                }
            },
        );
        let confirming = async {
            starts.recv().await.unwrap();
            *locked(&token) = Some("two".to_owned());
            gate.publish(BTreeMap::new());
            starts.recv().await.unwrap();
        };
        tokio::select! {
            () = supervised => panic!("the connector was given up"),
            done = tokio::time::timeout(BOUND, confirming) => done.expect("started again"),
        }
    }

    #[tokio::test]
    async fn a_connector_stops_on_a_token_change_and_starts_again_when_confirmed() {
        let gate = std::sync::Arc::new(ChatGate::default());
        let token = std::sync::Arc::new(Mutex::new(Some("one".to_owned())));
        let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn({
            let (gate, token) = (gate.clone(), token.clone());
            async move {
                gate.supervise(
                    || vec![locked(&token).clone()],
                    || {
                        started.send(locked(&token).clone()).unwrap();
                        std::future::pending::<()>()
                    },
                )
                .await;
            }
        });
        let next = tokio::time::timeout(BOUND, starts.recv()).await.unwrap();
        assert_eq!(next, Some(Some("one".to_owned())));
        *locked(&token) = None;
        gate.publish(BTreeMap::new());
        tokio::time::timeout(BOUND, gate.stopped_using(&[]))
            .await
            .expect("the connector let go of the old token");
        *locked(&token) = Some("two".to_owned());
        gate.publish(BTreeMap::new());
        let next = tokio::time::timeout(BOUND, starts.recv()).await.unwrap();
        assert_eq!(next, Some(Some("two".to_owned())));
        task.abort();
    }

    #[test]
    fn only_a_refusal_of_a_token_still_configured_is_current() {
        let gate = ChatGate::default();
        let withheld = Withheld {
            code: CHAT_TOKEN_IN_USE,
            message: "the Slack token is used by another bot".into(),
            bot: SupervisorId::parse("work").unwrap(),
            tokens: vec![Claim::new(
                crate::chat::slack::PLATFORM,
                sha256_hex("xoxb-one"),
            )],
        };
        gate.publish(BTreeMap::from([(crate::chat::slack::PLATFORM, withheld)]));
        let reading = |token: &'static str| {
            move |name: &str| (name == "SLACK_BOT_TOKEN").then(|| token.to_owned())
        };
        assert_eq!(gate.current(reading("xoxb-one")).len(), 1);
        assert!(gate.current(reading("xoxb-two")).is_empty());
    }
}
