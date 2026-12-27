//! This computer as a paired phone's mail watcher.
//!
//! The phone selects it with a delivery capability over the paired encrypted route
//! (`PUT /api/v1/mail/watcher`). For every new message of the watched account the daemon seals
//! sender, subject and Smart Inbox class with the phone's `push_seal` key and hands the envelope to the relay,
//! which holds the APNs and FCM credentials; this computer needs none. An alert the relay did not
//! take is sent again for up to an hour. It checks in every 15 minutes while the account's mail
//! sync is succeeding, so the relay reports it lost when the computer cannot sign in, cannot reach
//! the server or its sync stopped.
//!
//! The selections live in one owner-only file beside the device store, so they survive a daemon
//! restart. A capability the relay refuses, or an unpaired phone, removes its selection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferryx_foundation::ipc_error::IpcError;
use ferryx_mail_proto::MailEvent;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch, Notify};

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
/// Alerts waiting for the relay. The oldest make room for new ones.
const MAX_WAITING_ALERTS: usize = 100;
/// After this the phone's own syncs have found the mail.
const MAX_ALERT_AGE_SECS: u64 = 60 * 60;
const RETRY_SECS: u64 = 5;
const MAX_RETRY_SECS: u64 = 5 * 60;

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
    alert: &Alert,
    key_b64: &str,
    seq: u64,
) -> Result<crate::remote::push_seal::SealedEnvelope, String> {
    let watch = &alert.watch;
    let key = crate::remote::push_seal::decode_key_b64(key_b64).map_err(|e| e.to_string())?;
    let mail_key = notification_key(&watch.phone_account_id, &alert.message_id);
    let clip = |text: &str, max: usize| text.chars().take(max).collect::<String>();
    let plaintext = serde_json::json!({
        "agent_id": "",
        "state": "new-mail",
        "title": clip(&alert.sender, MAX_SENDER_CHARS),
        "body": clip(&alert.subject, MAX_SUBJECT_CHARS),
        "url": "/?panel=mail",
        "mail_key": mail_key,
        // The phone applies the account's alert setting with these.
        "account": watch.phone_account_id,
        "category": alert.category,
    })
    .to_string();
    let id = uuid::Uuid::new_v4().to_string();
    // One per message, so an alert never replaces another; it says nothing about the mail.
    let structural =
        crate::remote::push_seal::structural_key("mail", &watch.mailbox_handle, &alert.id);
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

/// A new message whose alert the relay has not accepted yet. It is sealed for each attempt,
/// because the phone refuses an envelope it has seen and a sequence number below its last one,
/// and its other pushes take numbers in the meantime. When an attempt arrived and only its answer
/// was lost, the phone knows the message by its `mail_key`.
#[derive(Clone)]
struct Alert {
    id: String,
    watch: HostWatch,
    message_id: String,
    sender: String,
    subject: String,
    category: String,
    queued_at: u64,
    next_attempt: u64,
    retry_secs: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Posted {
    Accepted,
    /// Asking again cannot help.
    Refused,
    /// The relay was not reached, or could not take or deliver it now.
    Retry,
}

pub struct Watcher {
    path: PathBuf,
    phones: Arc<dyn PairedPhones>,
    http: reqwest::Client,
    /// By mailbox handle.
    checked_in: Mutex<HashMap<String, u64>>,
    /// When each account last synced successfully. Absent until a pass succeeds, and again
    /// after one fails, so this computer never claims to watch mail it does not fetch.
    synced: Mutex<HashMap<String, u64>>,
    /// Oldest first.
    alerts: Mutex<VecDeque<Alert>>,
    queued: Notify,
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
            checked_in: Mutex::default(),
            synced: Mutex::default(),
            alerts: Mutex::default(),
            queued: Notify::new(),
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

    async fn forget(&self, watch: &HostWatch) {
        self.checked_in.lock().remove(&watch.mailbox_handle);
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

    /// A refused capability forgets the selection.
    async fn post(&self, watch: &HostWatch, route: &str, body: Option<String>) -> Posted {
        let url = format!(
            "{}/api/mail/v1/host-watch/{}/{route}",
            watch.relay_url, watch.mailbox_handle
        );
        let mut request = self.http.post(url).bearer_auth(&watch.capability);
        if let Some(body) = body {
            request = request.body(body);
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => Posted::Accepted,
            Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                self.forget(watch).await;
                Posted::Refused
            }
            Ok(response) => {
                let status = response.status();
                tracing::warn!(%status, "the relay refused a mail watcher request");
                if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    Posted::Retry
                } else {
                    Posted::Refused
                }
            }
            Err(error) => {
                tracing::warn!("the relay was not reached: {}", error.without_url());
                Posted::Retry
            }
        }
    }

    /// Checks in every selection that is due at `now` and whose account is among `accounts`.
    pub async fn tick(&self, now: u64, accounts: &HashSet<String>) {
        for watch in self.watches().await {
            if !self.phones.paired(&watch.device_id) {
                self.forget(&watch).await;
                continue;
            }
            let due = self
                .checked_in
                .lock()
                .get(&watch.mailbox_handle)
                .is_none_or(|last| now.saturating_sub(*last) >= CHECKIN_INTERVAL_SECS);
            let able = accounts.contains(&watch.account_id)
                && self
                    .synced
                    .lock()
                    .get(&watch.account_id)
                    .is_some_and(|last| now.saturating_sub(*last) <= MAX_SYNC_SILENCE_SECS);
            if due && able && self.post(&watch, "checkin", None).await == Posted::Accepted {
                self.checked_in.lock().insert(watch.mailbox_handle, now);
            }
        }
    }

    /// Takes in one event without waiting for the relay: an alert is only queued here.
    pub async fn on_event(&self, event: MailEvent, now: u64) {
        match event {
            MailEvent::Connection {
                account_id,
                connected: true,
            } => {
                self.synced.lock().insert(account_id, now);
            }
            MailEvent::Connection { account_id, .. }
            | MailEvent::AuthRequired { account_id, .. } => {
                self.synced.lock().remove(&account_id);
            }
            MailEvent::Sync {
                account_id, state, ..
            } if state == "error" => {
                self.synced.lock().remove(&account_id);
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
                    self.queue(Alert {
                        id: uuid::Uuid::new_v4().to_string(),
                        watch,
                        message_id: message_id.clone(),
                        sender: sender.clone(),
                        subject: subject.clone(),
                        category: category.clone(),
                        queued_at: now,
                        next_attempt: now,
                        retry_secs: RETRY_SECS,
                    });
                }
            }
            _ => {}
        }
    }

    /// `missed` events were overwritten before they were read. One may have been a failed sync, so
    /// no account counts as synced until its next successful pass. A missed message reaches the
    /// phone with its own next sync.
    fn on_missed_events(&self, missed: u64) {
        tracing::warn!(missed, "mail events were missed");
        self.synced.lock().clear();
    }

    fn queue(&self, alert: Alert) {
        let mut alerts = self.alerts.lock();
        if alerts.len() >= MAX_WAITING_ALERTS {
            tracing::warn!("a mail alert was dropped: too many wait for the relay");
            alerts.pop_front();
        }
        alerts.push_back(alert);
        self.queued.notify_one();
    }

    /// Sends the queued alerts, again until the relay accepts them. Never ends.
    async fn deliver(&self) {
        loop {
            self.send_due(unix_now()).await;
            let next = self.alerts.lock().iter().map(|a| a.next_attempt).min();
            let due = async {
                match next {
                    Some(at) => {
                        let wait = Duration::from_secs(at.saturating_sub(unix_now()));
                        tokio::time::sleep(wait).await;
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = due => {}
                () = self.queued.notified() => {}
            }
        }
    }

    /// One attempt at every alert that is due at `now`, oldest first.
    async fn send_due(&self, now: u64) {
        self.alerts
            .lock()
            .retain(|alert| now.saturating_sub(alert.queued_at) < MAX_ALERT_AGE_SECS);
        while let Some(alert) = self.next_due(now) {
            let posted = self.send(&alert).await;
            self.settle(&alert.id, posted, now);
        }
    }

    fn next_due(&self, now: u64) -> Option<Alert> {
        let alerts = self.alerts.lock();
        alerts.iter().find(|a| a.next_attempt <= now).cloned()
    }

    async fn send(&self, alert: &Alert) -> Posted {
        // The phone may have revoked this computer while the alert waited.
        if !self.phones.paired(&alert.watch.device_id)
            || !self.watches().await.contains(&alert.watch)
        {
            return Posted::Refused;
        }
        let (phones, sealed) = (Arc::clone(&self.phones), alert.clone());
        let envelope = ferryx_foundation::blocking::run_blocking(move || {
            let Some((key, seq)) = phones.seal_key(&sealed.watch.device_id) else {
                return Err(IpcError::internal("the phone has no seal key"));
            };
            seal(&sealed, &key, seq)
                .and_then(|e| serde_json::to_string(&e).map_err(|e| e.to_string()))
                .map_err(IpcError::internal)
        })
        .await;
        match envelope {
            Ok(envelope) => self.post(&alert.watch, "signal", Some(envelope)).await,
            Err(error) => {
                tracing::warn!("a mail alert was not sealed: {}", error.message);
                Posted::Refused
            }
        }
    }

    fn settle(&self, id: &str, posted: Posted, now: u64) {
        let mut alerts = self.alerts.lock();
        // Gone when newer alerts took its place during the attempt.
        let Some(index) = alerts.iter().position(|alert| alert.id == id) else {
            return;
        };
        if posted == Posted::Retry {
            let alert = &mut alerts[index];
            alert.next_attempt = now + alert.retry_secs;
            alert.retry_secs = (alert.retry_secs * 2).min(MAX_RETRY_SECS);
        } else {
            alerts.remove(index);
        }
    }
}

async fn next_event(
    events: &mut Option<broadcast::Receiver<MailEvent>>,
) -> Result<MailEvent, RecvError> {
    match events {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Reads the mail events and, every minute and after a change of the selections, hands this
/// computer's accounts to the check-ins. Ends with the gateway. The mail store is opened only
/// once a phone selected this computer.
async fn follow(
    state: &Weak<RemoteGatewayState>,
    watcher: &Watcher,
    accounts: &watch::Sender<HashSet<String>>,
) {
    let mut events = None;
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while state.strong_count() > 0 {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = changed().notified() => {}
            event = next_event(&mut events) => {
                match event {
                    Ok(event) => watcher.on_event(event, unix_now()).await,
                    Err(RecvError::Lagged(missed)) => watcher.on_missed_events(missed),
                    Err(RecvError::Closed) => events = None,
                }
                continue;
            }
        }
        if watcher.watches().await.is_empty() {
            continue;
        }
        match mail_gateway_service().accounts().await {
            Ok(found) => {
                if events.is_none() {
                    events = mail_gateway_service()
                        .ensure_open()
                        .await
                        .ok()
                        .map(|sender| sender.subscribe());
                }
                accounts.send_replace(found.into_iter().map(|(id, _)| id).collect());
            }
            Err(error) => {
                tracing::warn!(code = ?error.code, "mail watching waits for the mail store")
            }
        }
    }
}

/// Runs for the life of the gateway.
pub fn spawn(state: &Arc<RemoteGatewayState>) -> Option<tokio::task::JoinHandle<()>> {
    let path = store_path(state)?;
    let phones = Arc::new(Gateway(Arc::downgrade(state)));
    let watcher = match Watcher::new(path, phones) {
        Ok(watcher) => watcher,
        Err(error) => {
            tracing::warn!("mail watching is unavailable: {error}");
            return None;
        }
    };
    let state = Arc::downgrade(state);
    Some(ferryx_foundation::task::spawn(async move {
        let (accounts, mut due) = watch::channel(HashSet::new());
        let check_ins = async {
            while due.changed().await.is_ok() {
                let accounts = due.borrow_and_update().clone();
                watcher.tick(unix_now(), &accounts).await;
            }
        };
        // Side by side, so a slow or unreachable relay never holds up the event receiver.
        tokio::select! {
            () = follow(&state, &watcher, &accounts) => {}
            () = check_ins => {}
            () = watcher.deliver() => {}
        }
    }))
}

#[cfg(test)]
#[path = "mail_watcher_host_tests.rs"]
mod tests;
