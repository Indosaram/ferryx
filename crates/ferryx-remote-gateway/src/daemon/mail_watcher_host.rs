//! This computer as a paired phone's mail watcher.
//!
//! The phone selects it with a delivery capability over the paired encrypted route
//! (`PUT /api/v1/mail/watcher`). For every new message of the watched account the daemon seals
//! sender, subject and Smart Inbox class with the phone's `push_seal` key and hands the envelope to the relay,
//! which holds the APNs and FCM credentials; this computer needs none. It checks in every 15
//! minutes while the account's mail sync is succeeding, so the relay reports it lost when the
//! computer cannot sign in, cannot reach the server or its sync stopped.
//!
//! The selections live in one owner-only file beside the device store, so they survive a daemon
//! restart. A capability the relay refuses, or an unpaired phone, removes its selection.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferryx_foundation::ipc_error::IpcError;
use ferryx_mail_proto::MailEvent;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, Notify};

use crate::mail_service::mail_gateway_service;
use crate::remote::state::RemoteGatewayState;

const FILE: &str = "mail-host-watches.json";
/// Three attempts fit into the relay's 45 minutes.
const CHECKIN_INTERVAL_SECS: u64 = 15 * 60;
const TICK: Duration = Duration::from_secs(60);
/// A successful sync older than this means the sync stopped: the longest sync interval the owner
/// can choose is 60 minutes (`ferryx_mail::sync::set_sync_interval_minutes`).
const MAX_SYNC_SILENCE_SECS: u64 = 75 * 60;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_SENDER_CHARS: usize = 100;
const MAX_SUBJECT_CHARS: usize = 250;
const MAX_WATCHES: usize = 100;

/// What the phone hands this computer.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostWatchRequest {
    /// The address of the account, which this computer must already have.
    pub account_email: String,
    /// The phone's own ID of the account, which its notification keys are made of.
    pub phone_account_id: String,
    pub mailbox_handle: String,
    pub relay_url: String,
    pub capability: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostWatch {
    /// The paired phone, whose seal key and grant the envelopes use.
    pub device_id: String,
    pub account_id: String,
    pub phone_account_id: String,
    pub mailbox_handle: String,
    pub relay_url: String,
    pub capability: String,
}

impl HostWatch {
    /// `None` for a request that could send the capability or mail somewhere unintended.
    pub fn new(device_id: &str, account_id: &str, request: HostWatchRequest) -> Option<Self> {
        let token = |value: &str, max: usize| {
            !value.is_empty()
                && value.len() <= max
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        let url = url::Url::parse(&request.relay_url).ok()?;
        let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        let secure = url.scheme() == "https" || (url.scheme() == "http" && loopback);
        (secure
            && token(&request.mailbox_handle, 64)
            && token(&request.capability, 128)
            && request.capability.len() >= 32
            && token(&request.phone_account_id, 128))
        .then(|| Self {
            device_id: device_id.to_string(),
            account_id: account_id.to_string(),
            phone_account_id: request.phone_account_id,
            mailbox_handle: request.mailbox_handle,
            relay_url: request.relay_url.trim_end_matches('/').to_string(),
            capability: request.capability,
        })
    }
}

/// The file of an explicit or persistent gateway; `None` for an in-memory one.
pub fn store_path(state: &RemoteGatewayState) -> Option<PathBuf> {
    state.identity_dir.as_ref().map(|dir| dir.join(FILE))
}

fn changed() -> &'static Notify {
    static CHANGED: OnceLock<Notify> = OnceLock::new();
    CHANGED.get_or_init(Notify::new)
}

/// Blocking.
pub fn load(path: &Path) -> std::io::Result<Vec<HostWatch>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Blocking.
fn edit(path: &Path, change: impl FnOnce(&mut Vec<HostWatch>)) -> std::io::Result<()> {
    let lock = ferryx_foundation::remote_paths::lock_private_json(path)?;
    let mut watches = load(path)?;
    change(&mut watches);
    ferryx_foundation::remote_paths::write_private_json_locked(path, &watches, &lock)
}

/// Stores the selection, replacing the one of the same relay mailbox, and wakes the worker.
/// Blocking.
pub fn select(path: &Path, watch: HostWatch) -> std::io::Result<()> {
    let mut full = false;
    edit(path, |watches| {
        watches.retain(|w| w.mailbox_handle != watch.mailbox_handle);
        full = watches.len() >= MAX_WATCHES;
        if !full {
            watches.push(watch);
        }
    })?;
    if full {
        return Err(std::io::Error::other("too many watched mailboxes"));
    }
    changed().notify_one();
    Ok(())
}

/// Forgets the phone's selection of one mailbox. Blocking.
pub fn revoke(path: &Path, device_id: &str, mailbox_handle: &str) -> std::io::Result<()> {
    edit(path, |watches| {
        watches.retain(|w| w.device_id != device_id || w.mailbox_handle != mailbox_handle)
    })?;
    changed().notify_one();
    Ok(())
}

/// The stored account of `email`, compared without regard to case.
pub fn account_for_email<'a>(
    accounts: impl IntoIterator<Item = (&'a str, &'a str)>,
    email: &str,
) -> Option<String> {
    accounts
        .into_iter()
        .find(|(_, address)| address.eq_ignore_ascii_case(email.trim()))
        .map(|(id, _)| id.to_string())
}

/// What the worker needs of the gateway's paired devices. Blocking.
pub trait PairedPhones: Send + Sync {
    fn paired(&self, device_id: &str) -> bool;
    /// The phone's seal key and the next sequence number for it.
    fn seal_key(&self, device_id: &str) -> Option<(String, u64)>;
}

struct Gateway(Weak<RemoteGatewayState>);

impl PairedPhones for Gateway {
    fn paired(&self, device_id: &str) -> bool {
        self.0
            .upgrade()
            .is_none_or(|state| state.auth_manager.live_device(device_id).is_some())
    }

    fn seal_key(&self, device_id: &str) -> Option<(String, u64)> {
        let state = self.0.upgrade()?;
        let key = state.push.store.device_seal_key(device_id)?;
        match state.push.store.next_seal_seq(device_id) {
            Ok(seq) => Some((key, seq)),
            Err(error) => {
                tracing::warn!("mail watcher sequence was not saved: {error}");
                None
            }
        }
    }
}

/// The same value the phone computes (`mail/arrivals.rs`), so a message is announced once.
fn notification_key(account_id: &str, message_id: &str) -> String {
    let message_id = message_id.trim();
    let message_id = message_id.strip_prefix('<').unwrap_or(message_id);
    let message_id = message_id.strip_suffix('>').unwrap_or(message_id);
    let digest = Sha256::new()
        .chain_update(account_id.as_bytes())
        .chain_update([0])
        .chain_update(message_id.as_bytes())
        .finalize();
    format!("mail-new:{digest:x}")
}

fn seal(
    watch: &HostWatch,
    key_b64: &str,
    seq: u64,
    message_id: &str,
    sender: &str,
    subject: &str,
    category: &str,
) -> Result<crate::remote::push_seal::SealedEnvelope, String> {
    let key = crate::remote::push_seal::decode_key_b64(key_b64).map_err(|e| e.to_string())?;
    let mail_key = notification_key(&watch.phone_account_id, message_id);
    let clip = |text: &str, max: usize| text.chars().take(max).collect::<String>();
    let plaintext = serde_json::json!({
        "agent_id": "",
        "state": "new-mail",
        "title": clip(sender, MAX_SENDER_CHARS),
        "body": clip(subject, MAX_SUBJECT_CHARS),
        "url": "/?panel=mail",
        "mail_key": mail_key,
        // The phone applies the account's alert setting with these.
        "account": watch.phone_account_id,
        "category": category,
    })
    .to_string();
    let id = uuid::Uuid::new_v4().to_string();
    // One per message, so an alert never replaces another; it says nothing about the mail.
    let structural = crate::remote::push_seal::structural_key("mail", &watch.mailbox_handle, &id);
    crate::remote::push_seal::seal_push_envelope(
        &key,
        &watch.device_id,
        &id,
        "new-mail",
        seq,
        &structural,
        plaintext.as_bytes(),
    )
    .map_err(|e| e.to_string())
}

pub struct Watcher {
    path: PathBuf,
    phones: Arc<dyn PairedPhones>,
    http: reqwest::Client,
    /// By mailbox handle.
    checked_in: HashMap<String, u64>,
    /// When each account last synced successfully. Absent until a pass succeeds, and again
    /// after one fails, so this computer never claims to watch mail it does not fetch.
    synced: HashMap<String, u64>,
}

impl Watcher {
    pub fn new(path: PathBuf, phones: Arc<dyn PairedPhones>) -> Result<Self, reqwest::Error> {
        Ok(Self {
            path,
            phones,
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            checked_in: HashMap::new(),
            synced: HashMap::new(),
        })
    }

    async fn watches(&self) -> Vec<HostWatch> {
        let path = self.path.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            load(&path).map_err(|error| IpcError::internal(error.to_string()))
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!("mail watcher selections are unreadable: {}", error.message);
            Vec::new()
        })
    }

    async fn forget(&mut self, watch: &HostWatch) {
        self.checked_in.remove(&watch.mailbox_handle);
        let (path, gone) = (self.path.clone(), watch.clone());
        let removed = ferryx_foundation::blocking::run_blocking(move || {
            // Only this capability: the phone may have selected this computer again.
            edit(&path, |watches| watches.retain(|w| *w != gone))
                .map_err(|error| IpcError::internal(error.to_string()))
        })
        .await;
        if let Err(error) = removed {
            tracing::warn!("a revoked mail watch was not removed: {}", error.message);
        }
    }

    /// Whether the relay accepted. A refused capability forgets the selection.
    async fn post(&mut self, watch: &HostWatch, route: &str, body: Option<String>) -> bool {
        let url = format!(
            "{}/api/mail/v1/host-watch/{}/{route}",
            watch.relay_url, watch.mailbox_handle
        );
        let mut request = self.http.post(url).bearer_auth(&watch.capability);
        if let Some(body) = body {
            request = request.body(body);
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => true,
            Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                self.forget(watch).await;
                false
            }
            Ok(response) => {
                tracing::warn!(status = %response.status(), "the relay refused a mail watcher request");
                false
            }
            Err(error) => {
                tracing::warn!("the relay was not reached: {}", error.without_url());
                false
            }
        }
    }

    /// Checks in every selection that is due at `now` and whose account is among `accounts`.
    pub async fn tick(&mut self, now: u64, accounts: &HashSet<String>) {
        for watch in self.watches().await {
            if !self.phones.paired(&watch.device_id) {
                self.forget(&watch).await;
                continue;
            }
            let due = self
                .checked_in
                .get(&watch.mailbox_handle)
                .is_none_or(|last| now.saturating_sub(*last) >= CHECKIN_INTERVAL_SECS);
            let able = accounts.contains(&watch.account_id)
                && self
                    .synced
                    .get(&watch.account_id)
                    .is_some_and(|last| now.saturating_sub(*last) <= MAX_SYNC_SILENCE_SECS);
            if due && able && self.post(&watch, "checkin", None).await {
                self.checked_in.insert(watch.mailbox_handle.clone(), now);
            }
        }
    }

    pub async fn on_event(&mut self, event: MailEvent, now: u64) {
        match event {
            MailEvent::Connection {
                account_id,
                connected: true,
            } => {
                self.synced.insert(account_id, now);
            }
            MailEvent::Connection { account_id, .. }
            | MailEvent::AuthRequired { account_id, .. } => {
                self.synced.remove(&account_id);
            }
            MailEvent::Sync {
                account_id, state, ..
            } if state == "error" => {
                self.synced.remove(&account_id);
            }
            MailEvent::NewMail {
                account_id,
                message_id,
                sender,
                subject,
                category,
                ..
            } => {
                for watch in self.watches().await {
                    if watch.account_id != account_id || !self.phones.paired(&watch.device_id) {
                        continue;
                    }
                    let (phones, sealed) = (Arc::clone(&self.phones), watch.clone());
                    let (message, sender, subject, category) = (
                        message_id.clone(),
                        sender.clone(),
                        subject.clone(),
                        category.clone(),
                    );
                    let envelope = ferryx_foundation::blocking::run_blocking(move || {
                        let Some((key, seq)) = phones.seal_key(&sealed.device_id) else {
                            return Err(IpcError::internal("the phone has no seal key"));
                        };
                        seal(&sealed, &key, seq, &message, &sender, &subject, &category)
                            .and_then(|e| serde_json::to_string(&e).map_err(|e| e.to_string()))
                            .map_err(IpcError::internal)
                    })
                    .await;
                    match envelope {
                        Ok(envelope) => {
                            self.post(&watch, "signal", Some(envelope)).await;
                        }
                        Err(error) => {
                            tracing::warn!("a mail alert was not sealed: {}", error.message)
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

async fn next_event(events: &mut Option<broadcast::Receiver<MailEvent>>) -> Option<MailEvent> {
    let Some(receiver) = events else {
        return std::future::pending().await;
    };
    loop {
        match receiver.recv().await {
            Ok(event) => return Some(event),
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return None,
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Runs for the life of the gateway. The mail store is opened only once a phone selected this
/// computer.
pub fn spawn(state: &Arc<RemoteGatewayState>) -> Option<tokio::task::JoinHandle<()>> {
    let path = store_path(state)?;
    let phones = Arc::new(Gateway(Arc::downgrade(state)));
    let mut watcher = match Watcher::new(path, phones) {
        Ok(watcher) => watcher,
        Err(error) => {
            tracing::warn!("mail watching is unavailable: {error}");
            return None;
        }
    };
    let state = Arc::downgrade(state);
    Some(ferryx_foundation::task::spawn(async move {
        let mut events = None;
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while state.strong_count() > 0 {
            tokio::select! {
                _ = ticker.tick() => {}
                _ = changed().notified() => {}
                event = next_event(&mut events) => {
                    match event {
                        Some(event) => watcher.on_event(event, unix_now()).await,
                        None => events = None,
                    }
                    continue;
                }
            }
            if watcher.watches().await.is_empty() {
                continue;
            }
            match mail_gateway_service().accounts().await {
                Ok(accounts) => {
                    if events.is_none() {
                        events = mail_gateway_service()
                            .ensure_open()
                            .await
                            .ok()
                            .map(|sender| sender.subscribe());
                    }
                    let ids = accounts.into_iter().map(|(id, _)| id).collect();
                    watcher.tick(unix_now(), &ids).await;
                }
                Err(error) => {
                    tracing::warn!(code = ?error.code, "mail watching waits for the mail store")
                }
            }
        }
    }))
}

#[cfg(test)]
#[path = "mail_watcher_host_tests.rs"]
mod tests;
