//! The phone's side of the relay's content-free mail alert registry: one Ed25519 identity per
//! installation, its registration, signed requests, check-ins, mailboxes and the deletions that
//! still have to reach the relay. Nothing here blocks mail use: a failure is kept and retried on the
//! next run.
//!
//! All operations block on the keystore, the disk and the network.

mod client;
pub mod extension;
pub mod fast;
pub mod hosts;
pub mod rules;
pub mod settings;
pub mod system;
#[cfg(test)]
mod tests;
pub mod watches;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use client::Relay;

use super::commands::{blocking, MailAccess, MailCommandError, MailHost};
use super::keystore::{self, MailPlatform};
use crate::push::hook::HookOutcome;
use crate::push::registration::TokenStore;
use crate::push::signal::{MailSignal, SignalKind, SubscriptionAction};
use crate::push::{Router, Syncer};

/// The keystore name of the installation's Ed25519 seed.
const IDENTITY: &str = "ferryx-mail-alert-identity";
const CHECKIN_INTERVAL_SECS: u64 = 6 * 60 * 60;
/// How long the relay accepts the nonce of a registration.
const CHALLENGE_TTL_SECS: u64 = 600;

/// Serializes every read-modify-write of the state file, including the requests that lead to one.
/// Plain reads need no gate: the file is replaced atomically.
static GATE: Mutex<()> = Mutex::new(());
/// Woken, under [`GATE`], when the relay confirmed a registration.
static CONFIRMED: Condvar = Condvar::new();
/// How long a user action waits for the registration nonce to arrive by push.
const CONFIRM_WAIT: Duration = Duration::from_secs(20);
/// An attention notice was tapped and no run has taken it yet.
static ATTENTION_TAPPED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertsError {
    /// The relay has not confirmed this installation yet.
    NotRegistered,
    /// The account has no mailbox at the relay.
    NoMailbox,
    Offline(String),
    Relay {
        status: u16,
        code: String,
    },
    Storage(String),
}

impl AlertsError {
    /// Stable code for the UI.
    pub fn code(&self) -> String {
        match self {
            Self::NotRegistered => "NOT_REGISTERED".to_string(),
            Self::NoMailbox => "NO_MAILBOX".to_string(),
            Self::Offline(_) => "RELAY_UNREACHABLE".to_string(),
            Self::Relay { status, code } if code.is_empty() => format!("HTTP_{status}"),
            Self::Relay { code, .. } => code.clone(),
            Self::Storage(_) => "ALERT_STORAGE".to_string(),
        }
    }
}

impl std::fmt::Display for AlertsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline(detail) | Self::Storage(detail) => {
                write!(f, "{}: {detail}", self.code())
            }
            _ => f.write_str(&self.code()),
        }
    }
}

impl std::error::Error for AlertsError {}

/// Where this phone's relay registration stands; the registration tests read it.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertsStatus {
    /// Alerts were never turned on, or the last mailbox was removed.
    Off,
    /// Waiting for the push token's nonce.
    Pending,
    Registered,
    Unavailable {
        reason: String,
    },
}

/// What the relay is told about a new mailbox. The collapse ID is made here.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMailbox {
    /// `gmail`, `outlook`, `imap` or `pop3`.
    pub provider: String,
    /// Required for Gmail, the only case in which the relay learns an address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub google_id_token: Option<String>,
    #[serde(flatten)]
    pub settings: MailboxSettings,
}

/// The mailbox fields that can change; an absent one stays as it is.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_state: Option<String>,
    /// Base64 SHA-256 of the watcher's delivery capability: a fast-alert mailbox.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watcher_capability_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_subscription_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pulse_flag: Option<bool>,
}

/// What the phone knows about an account's mailbox at the relay.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneMailbox {
    /// `None` while the answer to its creation is outstanding.
    pub handle: Option<String>,
    /// Delivered notifications of this mailbox carry it.
    pub collapse_id: String,
    pub fast: bool,
    pub watch_state: Option<String>,
    pub watch_state_num: i64,
}

redacted_debug!(PhoneMailbox {
    show: [collapse_id, fast, watch_state, watch_state_num],
    hide: [handle]
});

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Deletion {
    account_id: String,
    handle: Option<String>,
    collapse_id: String,
}

redacted_debug!(Deletion {
    show: [account_id, collapse_id],
    hide: [handle]
});

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Pending {
    token: String,
    sent_at: u64,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Pending")
            .field("sent_at", &self.sent_at)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    wanted: bool,
    confirmed: bool,
    confirmed_token: Option<String>,
    pending: Option<Pending>,
    last_checkin: Option<u64>,
    /// The last check-in said the relay sends nothing now; checks in every run until it does.
    alerts_off: bool,
    /// The next check-in ignores the 6 hour limit.
    force: bool,
    /// An attention notice arrived; checks in until a foreground run did.
    attention: bool,
    unregister_due: bool,
    /// By account ID.
    mailboxes: BTreeMap<String, PhoneMailbox>,
    deletions: Vec<Deletion>,
    /// The mailbox a paired computer watches, by account ID.
    hosts: BTreeMap<String, String>,
    /// Mailboxes whose computer still has to be revoked at the relay.
    host_removals: Vec<String>,
    last_error: Option<String>,
    /// Fast alerts by account ID: the consent record and the switch.
    fast: BTreeMap<String, fast::Fast>,
    /// The iPhone notification slot (and relay collapse ID) of each account, by account ID.
    slots: BTreeMap<String, String>,
    /// The version of the last sealed upload; each one is higher.
    envelope_version: u64,
}

impl std::fmt::Debug for State {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("State")
            .field("wanted", &self.wanted)
            .field("confirmed", &self.confirmed)
            .field("last_checkin", &self.last_checkin)
            .field("last_error", &self.last_error)
            .finish_non_exhaustive()
    }
}

impl State {
    fn forget_registration(&mut self) {
        self.confirmed = false;
        self.confirmed_token = None;
        self.pending = None;
        self.last_checkin = None;
        self.alerts_off = false;
    }

    fn queue_deletion(&mut self, account_id: &str) {
        let Some(mailbox) = self.mailboxes.remove(account_id) else {
            return;
        };
        // Deleting the mailbox revokes its computer too.
        self.hosts.remove(account_id);
        self.force |= mailbox.fast;
        self.deletions.push(Deletion {
            account_id: account_id.to_string(),
            handle: mailbox.handle,
            collapse_id: mailbox.collapse_id,
        });
        self.unregister_due = self.mailboxes.is_empty();
    }

    fn checkin_due(&self, now: u64) -> bool {
        self.force
            || self.attention
            || self.alerts_off
            || self.last_checkin.is_none_or(|last| {
                now.checked_sub(last)
                    .is_none_or(|age| age >= CHECKIN_INTERVAL_SECS)
            })
            || self
                .mailboxes
                .values()
                .any(|m| m.fast && m.watch_state.as_deref() != Some("active"))
    }
}

/// Why a run happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    Foreground,
    Background,
    FastAlertsSwitched,
    AttentionNotice,
    /// A `resync` or `watcher-lost` signal.
    WatchSignal {
        handle: String,
        watch_state: String,
        number: i64,
    },
}

fn storage(error: impl std::fmt::Display) -> AlertsError {
    AlertsError::Storage(error.to_string())
}

/// Names a position only: serde quotes the value it rejects, and the stored state holds secrets.
fn corrupt_state(error: serde_json::Error) -> AlertsError {
    storage(format!(
        "stored alert state is corrupt at line {} column {}",
        error.line(),
        error.column()
    ))
}

fn gate() -> MutexGuard<'static, ()> {
    GATE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct Alerts<'a> {
    platform: &'a dyn MailPlatform,
    relay: Relay,
    now: u64,
    deadline: Option<Instant>,
    confirm_wait: Duration,
}

impl<'a> Alerts<'a> {
    pub fn new(platform: &'a dyn MailPlatform, relay: Relay) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        Self {
            platform,
            relay,
            now,
            deadline: None,
            confirm_wait: Duration::ZERO,
        }
    }

    /// For a user action: [`Self::register_first`] waits this long for the pushed nonce.
    pub fn waiting(mut self, wait: Duration) -> Self {
        self.confirm_wait = wait;
        self
    }

    /// Ends every request by `deadline`.
    pub fn until(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    fn dir(&self) -> Result<PathBuf, AlertsError> {
        let data = self
            .platform
            .data_dir()
            .map_err(|error| storage(format!("{error:?}")))?;
        Ok(data.join("mail-alerts"))
    }

    /// `None` on an installation that never used alerts.
    fn load(&self) -> Result<Option<State>, AlertsError> {
        match std::fs::read(self.dir()?.join("state.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(corrupt_state),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(storage(error)),
        }
    }

    /// The state, created for a new installation. A keystore entry that survived an uninstall
    /// (the iOS keychain) is removed first, so a reinstall gets a new identity.
    fn open(&self) -> Result<State, AlertsError> {
        if let Some(state) = self.load()? {
            return Ok(state);
        }
        let dir = self.dir()?;
        std::fs::create_dir_all(&dir).map_err(storage)?;
        self.platform
            .exclude_from_backup(&dir)
            .map_err(|error| storage(format!("{error:?}")))?;
        self.platform
            .delete(IDENTITY)
            .map_err(|error| storage(format!("{error:?}")))?;
        let state = State::default();
        self.save(&state)?;
        Ok(state)
    }

    fn save(&self, state: &State) -> Result<(), AlertsError> {
        let path = self.dir()?.join("state.json");
        let staging = path.with_extension("tmp");
        let bytes = serde_json::to_vec(state).map_err(storage)?;
        // Synced before the rename, so a queued deletion survives a power loss.
        std::fs::File::create(&staging)
            .and_then(|mut file| file.write_all(&bytes).and_then(|()| file.sync_all()))
            .and_then(|()| std::fs::rename(&staging, &path))
            .map_err(storage)
    }

    fn identity(&self) -> Result<SigningKey, AlertsError> {
        let seed = keystore::load_or_create_secret(self.platform, IDENTITY).map_err(storage)?;
        Ok(SigningKey::from_bytes(&seed))
    }

    fn tokens(&self) -> Result<TokenStore, AlertsError> {
        TokenStore::open(self.platform).map_err(storage)
    }

    /// A signed request of this installation. An answer saying the relay no longer has the
    /// device forgets the registration; the next run registers again.
    fn request(
        &self,
        state: &mut State,
        method: &str,
        path: &str,
        body: String,
    ) -> Result<client::Reply, AlertsError> {
        let key = self.identity()?;
        let reply = client::send(
            &self.relay,
            Some(&key),
            method,
            path,
            body,
            self.now,
            self.deadline,
        )?;
        match (reply.status, reply.code()) {
            (401, "DEVICE_NOT_FOUND") => {
                // The relay removed its mailboxes too, keeping their watcher deletions.
                state.forget_registration();
                state.mailboxes.clear();
                state.deletions.clear();
                state.hosts.clear();
                state.host_removals.clear();
                self.save(state)?;
                Err(AlertsError::NotRegistered)
            }
            (403, "DEVICE_UNCONFIRMED") => {
                state.forget_registration();
                self.save(state)?;
                Err(AlertsError::NotRegistered)
            }
            _ => Ok(reply),
        }
    }

    /// The user turned mail alerts on.
    pub fn enable(&self) -> Result<(), AlertsError> {
        {
            let _gate = gate();
            let mut state = self.open()?;
            state.wanted = true;
            state.unregister_due = false;
            self.save(&state)?;
        }
        self.run(Reason::Foreground)
    }

    /// Registers this installation before a mailbox is needed (deleting the last one
    /// unregistered it) and waits for the relay's nonce. Holds no lock while it waits.
    pub fn register_first(&self) -> Result<(), AlertsError> {
        let gate = gate();
        let mut state = self.open()?;
        state.wanted = true;
        state.unregister_due = false;
        self.save(&state)?;
        let sent = self.register(&mut state);
        self.save(&state)?;
        sent?;
        let confirmed = || self.load().is_ok_and(|s| s.is_some_and(|s| s.confirmed));
        // Without a push token no nonce can arrive.
        if !confirmed() && self.tokens()?.load().is_some() {
            drop(
                CONFIRMED
                    .wait_timeout_while(gate, self.confirm_wait, |_| !confirmed())
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
        if confirmed() {
            Ok(())
        } else {
            Err(AlertsError::NotRegistered)
        }
    }

    /// Everything that is due: registration, queued deletions, check-in and unregistration.
    pub fn run(&self, reason: Reason) -> Result<(), AlertsError> {
        let _gate = gate();
        let Some(mut state) = self.load()? else {
            return Ok(());
        };
        match &reason {
            Reason::Foreground | Reason::Background => {}
            Reason::FastAlertsSwitched => state.force = true,
            Reason::AttentionNotice => state.attention = true,
            Reason::WatchSignal {
                handle,
                watch_state,
                number,
            } => {
                state.force = true;
                let mailbox = state
                    .mailboxes
                    .values_mut()
                    .find(|m| m.handle.as_ref() == Some(handle));
                if let Some(mailbox) = mailbox.filter(|m| *number >= m.watch_state_num) {
                    mailbox.watch_state = Some(watch_state.clone());
                    mailbox.watch_state_num = *number;
                }
            }
        }
        self.save(&state)?;
        // A failed step must not keep the others from being tried.
        let registered = self.register(&mut state);
        let deleted = self.flush_deletions(&mut state);
        let revoked = self.flush_host_removals(&mut state);
        let checked_in = self.check_in(&mut state, reason == Reason::Foreground);
        let unregistered = self.unregister(&mut state);
        let outcome = registered
            .and(deleted)
            .and(revoked)
            .and(checked_in)
            .and(unregistered);
        state.last_error = outcome.as_ref().err().map(AlertsError::code);
        self.save(&state)?;
        outcome
    }

    /// Registers a new or rotated push token; the nonce then arrives as a push.
    fn register(&self, state: &mut State) -> Result<(), AlertsError> {
        if !state.wanted {
            return Ok(());
        }
        let Some(token) = self.tokens()?.load() else {
            return Ok(());
        };
        if state.confirmed && state.confirmed_token.as_ref() == Some(&token.token) {
            return Ok(());
        }
        // A clock set back since the request must not keep the challenge alive forever.
        if state.pending.as_ref().is_some_and(|p| {
            p.token == token.token
                && self
                    .now
                    .checked_sub(p.sent_at)
                    .is_some_and(|age| age < CHALLENGE_TTL_SECS)
        }) {
            return Ok(());
        }
        let mut body = json!({
            "publicKey": client::public_key(&self.identity()?),
            "pushPlatform": self.relay.push_platform,
            "pushToken": token.token,
        });
        if self.relay.push_platform == "apns" {
            body["apnsEnv"] = json!(if token.sandbox {
                "sandbox"
            } else {
                "production"
            });
        }
        // Saved before the request: the nonce may be handled by another process.
        state.pending = Some(Pending {
            token: token.token,
            sent_at: self.now,
        });
        self.save(state)?;
        let sent = client::send(
            &self.relay,
            None,
            "POST",
            "/register",
            body.to_string(),
            self.now,
            self.deadline,
        )
        .and_then(|reply| match reply.status {
            200 => Ok(()),
            _ => Err(reply.error()),
        });
        if sent.is_err() {
            state.pending = None;
        }
        sent
    }

    /// Answers the nonce the relay pushed to the token being registered.
    pub fn confirm(&self, nonce: &str) -> Result<(), AlertsError> {
        let _gate = gate();
        let Some(mut state) = self.load()? else {
            return Ok(());
        };
        let Some(pending) = state.pending.clone() else {
            return Ok(());
        };
        let body = json!({ "nonce": nonce }).to_string();
        let reply = self.request(&mut state, "POST", "/confirm", body)?;
        if reply.status != 200 {
            if matches!(reply.code(), "CHALLENGE_EXPIRED" | "CHALLENGE_NOT_PENDING") {
                state.pending = None;
            }
            state.last_error = Some(reply.error().code());
            self.save(&state)?;
            return Err(reply.error());
        }
        self.tokens()?
            .mark_registered(&pending.token)
            .map_err(storage)?;
        state.confirmed = true;
        state.confirmed_token = Some(pending.token);
        state.pending = None;
        state.last_checkin = Some(self.now);
        // The nonce arrived as a push, so the relay sends again.
        state.alerts_off = false;
        state.last_error = None;
        self.save(&state)?;
        CONFIRMED.notify_all();
        self.flush_deletions(&mut state)
    }

    fn remote_mailboxes(&self, state: &mut State) -> Result<Vec<Value>, AlertsError> {
        let reply = self.request(state, "GET", "/mailboxes", String::new())?;
        match reply.body["mailboxes"].as_array() {
            Some(mailboxes) if reply.status == 200 => Ok(mailboxes.clone()),
            _ => Err(reply.error()),
        }
    }

    /// Sends queued deletions. One stays queued until the relay says nothing remains, which for a
    /// watched mailbox means the watcher acknowledged.
    fn flush_deletions(&self, state: &mut State) -> Result<(), AlertsError> {
        if !state.confirmed {
            return Ok(());
        }
        for mut deletion in state.deletions.clone() {
            if deletion.handle.is_none() {
                // The answer to its creation was lost; the collapse ID finds it.
                let remote = self.remote_mailboxes(state)?;
                deletion.handle = handle_of(&remote, &deletion.collapse_id);
            }
            let gone = match &deletion.handle {
                None => true,
                Some(handle) => {
                    let path = format!("/mailboxes/{handle}");
                    let reply = self.request(state, "DELETE", &path, String::new())?;
                    match (reply.status, reply.code()) {
                        (204, _) | (404, "MAILBOX_NOT_FOUND") => true,
                        (202, _) => false,
                        _ => return Err(reply.error()),
                    }
                }
            };
            let queued = state
                .deletions
                .iter()
                .position(|d| d.collapse_id == deletion.collapse_id);
            if let Some(index) = queued {
                if gone {
                    state.deletions.remove(index);
                } else {
                    state.deletions[index] = deletion;
                }
                self.save(state)?;
            }
        }
        Ok(())
    }

    fn check_in(&self, state: &mut State, foreground: bool) -> Result<(), AlertsError> {
        if !state.confirmed || !state.checkin_due(self.now) {
            return Ok(());
        }
        let reply = self.request(state, "POST", "/checkin", String::new())?;
        let Some(answer) = reply.body["mailboxes"]
            .as_array()
            .filter(|_| reply.status == 200)
        else {
            return Err(reply.error());
        };
        // A mailbox the relay no longer lists has to be created again.
        state.mailboxes.retain(|_, mailbox| {
            let Some(handle) = &mailbox.handle else {
                return true;
            };
            let Some(watch) = answer
                .iter()
                .find(|w| w["mailboxHandle"].as_str() == Some(handle.as_str()))
            else {
                return false;
            };
            let number = watch["watchStateNum"].as_i64().unwrap_or(0);
            if number >= mailbox.watch_state_num {
                mailbox.watch_state = watch["watchState"].as_str().map(str::to_string);
                mailbox.watch_state_num = number;
            }
            true
        });
        state.last_checkin = Some(self.now);
        // Absent from a relay that predates the field.
        state.alerts_off = reply.body["alertsOff"].as_bool().unwrap_or(false);
        state.force = false;
        if foreground {
            state.attention = false;
        }
        self.save(state)
    }

    fn unregister(&self, state: &mut State) -> Result<(), AlertsError> {
        if !state.unregister_due || !state.mailboxes.is_empty() || !state.deletions.is_empty() {
            return Ok(());
        }
        if state.confirmed {
            match self.request(state, "DELETE", "/device", String::new()) {
                // An earlier answer was lost: the device is already gone.
                Err(AlertsError::NotRegistered) => {}
                Ok(reply) if reply.status == 204 => {}
                Ok(reply) => return Err(reply.error()),
                Err(error) => return Err(error),
            }
        }
        state.forget_registration();
        state.wanted = false;
        state.unregister_due = false;
        self.save(state)
    }

    /// Creates the account's mailbox, or updates the one it has. `NotRegistered` means the nonce
    /// is still outstanding: call again after it arrived.
    pub fn create_mailbox(
        &self,
        account_id: &str,
        mailbox: &NewMailbox,
    ) -> Result<PhoneMailbox, AlertsError> {
        let _gate = gate();
        let mut state = self.open()?;
        state.wanted = true;
        state.unregister_due = false;
        self.save(&state)?;
        self.register(&mut state)?;
        self.save(&state)?;
        if !state.confirmed {
            return Err(AlertsError::NotRegistered);
        }
        let fast = mailbox.settings.watcher_capability_hash.is_some();
        match state.mailboxes.get(account_id).cloned() {
            Some(PhoneMailbox {
                handle: Some(_), ..
            }) => return self.patch(&mut state, account_id, &mailbox.settings),
            Some(unanswered) => {
                let remote = self.remote_mailboxes(&mut state)?;
                if let Some(handle) = handle_of(&remote, &unanswered.collapse_id) {
                    if let Some(entry) = state.mailboxes.get_mut(account_id) {
                        entry.handle = Some(handle);
                    }
                    self.save(&state)?;
                    return self.patch(&mut state, account_id, &mailbox.settings);
                }
            }
            None => {}
        }
        let collapse_id = fast::slot(&mut state, account_id);
        // An earlier mailbox of this account whose handle was never learnt is found by the same
        // ID: it is deleted before another one can carry it.
        if state
            .deletions
            .iter()
            .any(|d| d.handle.is_none() && d.collapse_id == collapse_id)
        {
            self.flush_deletions(&mut state)?;
        }
        let mut entry = state
            .mailboxes
            .get(account_id)
            .cloned()
            .unwrap_or(PhoneMailbox {
                handle: None,
                collapse_id,
                fast,
                watch_state: None,
                watch_state_num: 0,
            });
        entry.fast = fast;
        // Saved before the request, so a lost answer cannot leave an unknown mailbox behind.
        state
            .mailboxes
            .insert(account_id.to_string(), entry.clone());
        self.save(&state)?;
        let mut body = serde_json::to_value(mailbox).map_err(storage)?;
        body["collapseId"] = json!(entry.collapse_id);
        let reply = self.request(&mut state, "POST", "/mailboxes", body.to_string())?;
        let Some(handle) = reply.body["mailboxHandle"]
            .as_str()
            .filter(|_| reply.status == 201)
        else {
            return Err(reply.error());
        };
        entry.handle = Some(handle.to_string());
        state
            .mailboxes
            .insert(account_id.to_string(), entry.clone());
        self.save(&state)?;
        if fast {
            self.fast_switched(&mut state);
        }
        Ok(state.mailboxes.get(account_id).cloned().unwrap_or(entry))
    }

    pub fn update_mailbox(
        &self,
        account_id: &str,
        settings: &MailboxSettings,
    ) -> Result<PhoneMailbox, AlertsError> {
        let _gate = gate();
        let mut state = self.load()?.ok_or(AlertsError::NoMailbox)?;
        if !state.confirmed {
            return Err(AlertsError::NotRegistered);
        }
        self.patch(&mut state, account_id, settings)
    }

    fn patch(
        &self,
        state: &mut State,
        account_id: &str,
        settings: &MailboxSettings,
    ) -> Result<PhoneMailbox, AlertsError> {
        let handle = state
            .mailboxes
            .get(account_id)
            .and_then(|m| m.handle.clone())
            .ok_or(AlertsError::NoMailbox)?;
        let body = serde_json::to_string(settings).map_err(storage)?;
        let reply = self.request(state, "PATCH", &format!("/mailboxes/{handle}"), body)?;
        if reply.status == 404 {
            state.mailboxes.remove(account_id);
            self.save(state)?;
            return Err(AlertsError::NoMailbox);
        }
        if reply.status != 200 {
            return Err(reply.error());
        }
        let mailbox = state
            .mailboxes
            .get_mut(account_id)
            .ok_or(AlertsError::NoMailbox)?;
        let switched = settings.watcher_capability_hash.is_some() && !mailbox.fast;
        mailbox.fast |= switched;
        let updated = mailbox.clone();
        self.save(state)?;
        if switched {
            self.fast_switched(state);
        }
        Ok(state.mailboxes.get(account_id).cloned().unwrap_or(updated))
    }

    /// The mailbox change already succeeded; a failed check-in stays forced for the next run.
    fn fast_switched(&self, state: &mut State) {
        state.force = true;
        report(self.save(state).and_then(|()| self.check_in(state, false)));
    }

    /// Queues the deletion of the account's mailbox on disk; [`Self::run`] sends it. Deleting the
    /// last mailbox also unregisters once the relay confirmed every deletion.
    pub fn queue_mailbox_deletion(&self, account_id: &str) -> Result<(), AlertsError> {
        let _gate = gate();
        let Some(mut state) = self.load()? else {
            return Ok(());
        };
        state.queue_deletion(account_id);
        self.save(&state)
    }

    /// Queues the deletion of every mailbox whose account `accounts` no longer lists. A mailbox
    /// is on disk before its account can be removed, so this finds what a process that ended
    /// between the removal and the queue left behind. `accounts` runs under the gate, so no
    /// mailbox can be newer than its answer.
    pub fn reconcile_accounts(
        &self,
        accounts: impl FnOnce() -> Result<Vec<String>, AlertsError>,
    ) -> Result<(), AlertsError> {
        let _gate = gate();
        let Some(mut state) = self
            .load()?
            .filter(|state| !state.mailboxes.is_empty() || !state.slots.is_empty())
        else {
            return Ok(());
        };
        let accounts = accounts()?;
        let known = state.slots.len();
        state.slots.retain(|id, _| accounts.contains(id));
        state.fast.retain(|id, _| accounts.contains(id));
        let removed: Vec<String> = state
            .mailboxes
            .keys()
            .filter(|id| !accounts.contains(id))
            .cloned()
            .collect();
        if removed.is_empty() && state.slots.len() == known {
            return Ok(());
        }
        for account_id in removed {
            state.queue_deletion(&account_id);
        }
        self.save(&state)
    }

    /// Deletes the account's mailbox, now or when the relay can be reached.
    pub fn delete_mailbox(&self, account_id: &str) -> Result<(), AlertsError> {
        self.queue_mailbox_deletion(account_id)?;
        self.run(Reason::Background)
    }

    pub fn mailbox(&self, account_id: &str) -> Result<Option<PhoneMailbox>, AlertsError> {
        Ok(self
            .load()?
            .and_then(|mut state| state.mailboxes.remove(account_id)))
    }

    /// Accounts with a server-watched (fast alert) mailbox.
    pub fn fast_accounts(&self) -> Result<Vec<String>, AlertsError> {
        Ok(self
            .load()?
            .map(|state| state.mailboxes)
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, mailbox)| mailbox.fast)
            .map(|(account_id, _)| account_id)
            .collect())
    }

    /// Whether the relay (or its watcher) has not yet confirmed a deletion for the account.
    pub fn deletion_pending(&self, account_id: &str) -> Result<bool, AlertsError> {
        Ok(self
            .load()?
            .is_some_and(|state| state.deletions.iter().any(|d| d.account_id == account_id)))
    }

    #[cfg(test)]
    pub fn status(&self) -> Result<AlertsStatus, AlertsError> {
        let Some(state) = self.load()?.filter(|state| state.wanted) else {
            return Ok(AlertsStatus::Off);
        };
        let unavailable = |reason: String| Ok(AlertsStatus::Unavailable { reason });
        if let Some(reason) = state.last_error {
            return unavailable(reason);
        }
        if state.confirmed {
            return Ok(AlertsStatus::Registered);
        }
        if self.tokens()?.load().is_none() {
            return unavailable("NO_PUSH_TOKEN".to_string());
        }
        Ok(AlertsStatus::Pending)
    }
}

fn handle_of(mailboxes: &[Value], collapse_id: &str) -> Option<String> {
    mailboxes
        .iter()
        .find(|m| m["collapseId"].as_str() == Some(collapse_id))
        .and_then(|m| m["mailboxHandle"].as_str())
        .map(str::to_string)
}

impl From<AlertsError> for MailCommandError {
    fn from(error: AlertsError) -> Self {
        Self::new(&error.code(), error.to_string())
    }
}

impl MailAccess {
    /// Runs a command of the alert screens on the open store.
    async fn on_alerts<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Alerts) -> Result<T, MailCommandError> + Send + 'static,
    ) -> Result<T, MailCommandError> {
        let host = Arc::clone(self.host());
        blocking(move || {
            host.ensure_open()?;
            let platform = host.platform()?;
            work(&Alerts::new(platform.as_ref(), Relay::from_build()).waiting(CONFIRM_WAIT))
        })
        .await
    }
}

fn report(result: Result<(), AlertsError>) {
    if let Err(error) = result {
        eprintln!("mail alerts are unavailable: {error}");
    }
}

/// Runs what is due on its own thread, so neither mail nor the UI waits for the relay.
pub fn spawn_run(platform: Box<dyn MailPlatform>, reason: Reason) {
    spawn(platform, move |alerts| {
        let outcome = alerts.run(reason);
        alerts.maintain_if_open();
        outcome
    });
}

/// [`Alerts::enable`] on its own thread.
pub(crate) fn spawn_enable(platform: Box<dyn MailPlatform>) {
    spawn(platform, |alerts| alerts.enable());
}

fn spawn(
    platform: Box<dyn MailPlatform>,
    work: impl FnOnce(&Alerts) -> Result<(), AlertsError> + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name("ferryx-mail-alerts".into())
        .spawn(move || report(work(&Alerts::new(platform.as_ref(), Relay::from_build()))));
    if let Err(error) = spawned {
        eprintln!("mail alerts did not run: {error}");
    }
}

/// The account was removed. Queued and sent off the mail path: a run holds the gate while it
/// talks to the relay. If the process ends first, the next launch finds the mailbox without an
/// account ([`Alerts::reconcile_accounts`]).
pub(crate) fn account_removed(mail: &MailHost, account_id: &str) {
    let account_id = account_id.to_string();
    removed(mail, move |alerts| {
        alerts.forget_fast(&account_id)?;
        alerts.delete_mailbox(&account_id)
    });
}

/// A thread was muted or unmuted, or a rule changed: the native alert code gets the new list.
pub(crate) fn decisions_changed(mail: &MailHost) {
    removed(mail, |alerts| {
        alerts.publish_extension();
        Ok(())
    });
}

/// An account was edited: a changed password is uploaded again while fast alerts are on.
pub(crate) fn account_changed(mail: &MailHost) {
    removed(mail, |alerts| {
        alerts.maintain_if_open();
        Ok(())
    });
}

/// The mail store was reset, which removed every account.
pub(crate) fn all_accounts_removed(mail: &MailHost) {
    removed(mail, |alerts| {
        alerts.forget_watches()?;
        alerts.reconcile_accounts(|| Ok(Vec::new()))?;
        alerts.run(Reason::Background)
    });
}

/// Runs `work` for a change of the stored accounts on its own thread.
fn removed(
    mail: &MailHost,
    work: impl FnOnce(&Alerts) -> Result<(), AlertsError> + Send + 'static,
) {
    match mail.platform() {
        Ok(platform) => spawn(platform, work),
        Err(error) => eprintln!("the mail alert work was not queued: {error}"),
    }
}

/// The run of an app launch: first queues what an interrupted account removal left behind.
pub(crate) fn spawn_launch_run(mail: Arc<MailHost>, reason: Reason) {
    match mail.platform() {
        Ok(platform) => spawn(platform, move |alerts| {
            // An unreadable store says nothing about which accounts exist.
            report(alerts.reconcile_accounts(|| {
                mail.account_ids()
                    .map_err(|error| AlertsError::Storage(error.code))
            }));
            let outcome = alerts.run(reason);
            alerts.maintain_if_open();
            outcome
        }),
        Err(error) => eprintln!("mail alerts did not run: {error}"),
    }
}

/// An attention notice was tapped on a platform that may not have a context yet: the foreground
/// run that follows the tap takes it.
pub fn attention_tapped() {
    ATTENTION_TAPPED.store(true, Ordering::SeqCst);
}

/// Why the app is in the foreground now.
pub(crate) fn foreground_reason() -> Reason {
    if ATTENTION_TAPPED.swap(false, Ordering::SeqCst) {
        Reason::AttentionNotice
    } else {
        Reason::Foreground
    }
}

/// The nonce handler of the signal registry.
pub(crate) fn register_handlers(router: &Router) {
    register_nonce_handler(router, Relay::from_build());
    fast::register_handler(router, Relay::from_build());
}

fn register_nonce_handler(router: &Router, relay: Relay) {
    router.register(
        SignalKind::RegistrationNonce,
        Arc::new(
            move |signal: &MailSignal, syncer: &dyn Syncer, deadline: Instant| {
                let MailSignal::RegistrationNonce { nonce } = signal else {
                    return HookOutcome::Ignored;
                };
                let mut outcome = HookOutcome::Failed;
                syncer.with_platform(&mut |platform| {
                    let alerts = Alerts::new(platform, relay.clone()).until(deadline);
                    match alerts.confirm(nonce) {
                        Ok(()) => outcome = HookOutcome::Synced { inserted: 0 },
                        Err(error) => eprintln!("mail alerts are unavailable: {error}"),
                    }
                });
                outcome
            },
        ),
    );
}

fn hook_reason(signal: Option<&MailSignal>) -> Option<Reason> {
    Some(match signal {
        // Its handler confirms.
        Some(MailSignal::RegistrationNonce { .. }) => return None,
        Some(MailSignal::AttentionNotice) => Reason::AttentionNotice,
        Some(MailSignal::SubscriptionAction {
            mailbox,
            action: SubscriptionAction::Resync { state, .. },
        }) => Reason::WatchSignal {
            handle: mailbox.clone(),
            watch_state: "active".to_string(),
            number: *state,
        },
        Some(MailSignal::SubscriptionAction {
            mailbox,
            action: SubscriptionAction::WatcherLost { reason, state },
        }) => Reason::WatchSignal {
            handle: mailbox.clone(),
            watch_state: reason.clone(),
            number: *state,
        },
        _ => Reason::Background,
    })
}

/// What every background hook does after its signal's handler.
pub(crate) fn after_hook(
    platform: &dyn MailPlatform,
    signal: Option<&MailSignal>,
    deadline: Instant,
) {
    if let Some(reason) = hook_reason(signal) {
        report(
            Alerts::new(platform, Relay::from_build())
                .until(deadline)
                .run(reason),
        );
    }
    watches::after_hook(platform, signal, deadline);
    if ferryx_mail::host::is_open() {
        Alerts::new(platform, Relay::from_build())
            .until(deadline)
            .maintain_fast(&fast::FastSources::store());
    }
}

#[cfg(test)]
mod deletion_debug_tests {
    #[test]
    fn a_queued_deletion_does_not_print_its_mailbox_handle() {
        let printed = format!(
            "{:?}",
            super::Deletion {
                account_id: "account".into(),
                handle: Some("s3cr3t-handle".into()),
                collapse_id: "collapse".into(),
            }
        );
        assert!(!printed.contains("s3cr3t"), "{printed}");
        assert!(printed.contains("account"), "{printed}");
    }
}
