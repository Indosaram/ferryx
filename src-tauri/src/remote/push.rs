//! Phone push: VAPID keys, subscriptions persisted per paired device, and the sender.
//!
//! The payload names the agent, its worktree and the state. Terminal content never enters it:
//! no screen text, transcript, command, secret or host path ([`AgentStateNotification::public`]
//! scrubs every free-text field at the send boundary).
//! Approved policy A6 supersedes the earlier decision-only plan D13: a new supervisor
//! escalation pushes as [`PushKind::Decision`], a finished turn as [`PushKind::Finished`]
//! (gated by [`FinishedMode`], default [`FinishedMode::LongTurns`]) and a session error as
//! [`PushKind::Error`] (on by default). Progress and retries never push. Each alert episode takes
//! at most one surface per subscription (hub `push_policy::DecisionGate::claim_alert_surface`),
//! and its loudness ([`AlertLoudness`]) is independent of its severity.
//! Sending goes through the async reqwest client; key and store disk I/O runs on blocking
//! workers.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub use ferryx_hub::supervisor::push_policy::{
    AlertLoudness, AlertSurface, RecipientPresence, SuppressReason,
};
/// Stored next to the auth store.
pub const PUSH_SUBSCRIPTIONS_FILE: &str = "push-subscriptions.json";
pub const PUSH_VAPID_FILE: &str = "push-vapid.json";
/// A turn at least this long counts as long for `FinishedMode::LongTurns`.
pub const LONG_TURN: Duration = Duration::from_secs(60);
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
/// Seconds a push service keeps an undelivered message.
const PUSH_TTL_SECS: u32 = 60 * 60;
/// VAPID `sub` contact claim. Apple's push service rejects a JWT without one.
const VAPID_SUBJECT: &str = "https://ferryx.app";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PushSubscriptionKeys {
    pub p256dh: String,
    pub auth: String,
}

/// The push payload, the shape the phone's service worker reads. `agent_id` is the backend
/// session id (the notification tag and the session opened on tap). Nothing from the terminal
/// screen is carried: only the agent name, the worktree name and the state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStateNotification {
    pub agent_id: String,
    pub agent_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    pub state: String, // "decision", "finished", "error" or "test"
    pub title: String,
    pub body: String,
    /// Where a tap goes (a path on the phone's own origin). Absent for the test alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Longest free-text field a push carries, in characters.
const PUSH_TEXT_MAX_CHARS: usize = 120;

impl AgentStateNotification {
    /// The alert kind this notification's state names; `None` for the test alert.
    pub fn kind(&self) -> Option<PushKind> {
        match self.state.as_str() {
            "decision" => Some(PushKind::Decision),
            "finished" => Some(PushKind::Finished),
            "error" => Some(PushKind::Error),
            _ => None,
        }
    }

    /// How loud this alert is for a subscription with `overrides`. The test alert is `Active`.
    pub fn loudness(&self, overrides: &LoudnessOverrides) -> AlertLoudness {
        self.kind()
            .map_or(AlertLoudness::Active, |kind| overrides.resolve(kind))
    }

    /// The payload allowlist, applied at every send: free text is scrubbed of host paths, URL
    /// credentials and queries, bearer tokens, PIN-like numbers and control or bidi characters,
    /// and bounded; a tap target that is not one of our own panel paths is dropped.
    pub fn public(&self) -> Self {
        Self {
            agent_id: self
                .agent_id
                .chars()
                .filter(|c| !is_hidden_char(*c))
                .collect(),
            agent_name: scrub_push_text(&self.agent_name),
            worktree: self
                .worktree
                .as_deref()
                .map(scrub_push_text)
                .filter(|label| !label.is_empty()),
            state: self.state.clone(),
            title: scrub_push_text(&self.title),
            body: scrub_push_text(&self.body),
            url: self.url.clone().filter(|url| is_panel_link(url)),
        }
    }
}

/// A tap target we issued: a same-origin `/?panel=` path with no control characters.
fn is_panel_link(url: &str) -> bool {
    url.starts_with("/?panel=")
        && url.len() <= 2048
        && !url.chars().any(|c| c.is_control() || c == '\\')
}

fn is_hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// One whitespace-free token of push text, made safe to show on a lock screen.
fn scrub_token(token: &str) -> String {
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return match url::Url::parse(token) {
            Ok(mut url) => {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                url.set_query(None);
                url.set_fragment(None);
                url.to_string()
            }
            Err(_) => "[link]".to_string(),
        };
    }
    let digits = token.trim_matches(|c: char| !c.is_ascii_digit());
    if digits.len() == 6 && digits.chars().all(|c| c.is_ascii_digit()) {
        return token.replace(digits, "[redacted]");
    }
    token.to_string()
}

/// The free-text scrub every push field goes through (see [`AgentStateNotification::public`]).
pub fn scrub_push_text(raw: &str) -> String {
    let visible: String = raw
        .chars()
        .map(|c| if is_hidden_char(c) { ' ' } else { c })
        .collect();
    let without_paths = crate::remote::browser_security::sanitize_public_string(&visible);
    let mut out: Vec<String> = Vec::new();
    let mut redact_next = false;
    for token in without_paths.split_whitespace() {
        if redact_next {
            out.push("[redacted]".to_string());
            redact_next = false;
            continue;
        }
        if token.eq_ignore_ascii_case("bearer") {
            redact_next = true;
            out.push(token.to_string());
            continue;
        }
        out.push(scrub_token(token));
    }
    let joined = out.join(" ");
    match joined.char_indices().nth(PUSH_TEXT_MAX_CHARS) {
        Some((cut, _)) => format!("{}...", &joined[..cut]),
        None => joined,
    }
}

pub fn format_agent_push_payload(notif: &AgentStateNotification) -> Result<String, String> {
    serde_json::to_string(notif).map_err(|e| e.to_string())
}

/// The Web Push body: the notification plus its `loudness`, which the service worker maps to
/// `silent` / `requireInteraction`.
pub fn format_agent_push_payload_with_loudness(
    notif: &AgentStateNotification,
    loudness: AlertLoudness,
) -> Result<String, String> {
    let mut value = serde_json::to_value(notif).map_err(|e| e.to_string())?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "loudness".to_string(),
            serde_json::to_value(loudness).map_err(|e| e.to_string())?,
        );
    }
    serde_json::to_string(&value).map_err(|e| e.to_string())
}

/// When a finished turn is pushed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FinishedMode {
    Off,
    #[default]
    LongTurns,
    EveryTurn,
}

impl FinishedMode {
    pub fn allows(self, turn: Duration) -> bool {
        match self {
            FinishedMode::Off => false,
            FinishedMode::LongTurns => turn >= LONG_TURN,
            FinishedMode::EveryTurn => true,
        }
    }
}

fn default_true() -> bool {
    true
}

/// The owner's loudness per alert kind on one subscription; an unset kind uses its default
/// ([`AlertLoudness`] is decoupled from severity, so this never changes a badge or state).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoudnessOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<AlertLoudness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<AlertLoudness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AlertLoudness>,
}

impl LoudnessOverrides {
    /// The owner's choice for `kind`, if any.
    pub fn get(&self, kind: PushKind) -> Option<AlertLoudness> {
        match kind {
            PushKind::Decision => self.decision,
            PushKind::Finished => self.finished,
            PushKind::Error => self.error,
        }
    }

    pub fn resolve(&self, kind: PushKind) -> AlertLoudness {
        self.get(kind).unwrap_or(kind.default_loudness())
    }

    /// Applies the kinds `update` names, keeping the rest.
    pub fn merge(&mut self, update: &LoudnessOverrides) {
        self.decision = update.decision.or(self.decision);
        self.finished = update.finished.or(self.finished);
        self.error = update.error.or(self.error);
    }
}

/// Body of `POST /api/push/subscribe`: the browser subscription plus the alert preferences.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PushSubscribeRequest {
    pub endpoint: String,
    pub keys: PushSubscriptionKeys,
    #[serde(default = "default_true")]
    pub phone_needs_input: bool,
    #[serde(default)]
    pub phone_finished_mode: FinishedMode,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PushApnsSubscribeRequest {
    pub token: String,
    #[serde(default = "default_true")]
    pub phone_needs_input: bool,
    #[serde(default)]
    pub sandbox: bool,
}

/// Body of `POST /api/push/preferences`. Absent fields keep their stored value.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushPreferences {
    #[serde(default)]
    pub phone_needs_input: Option<bool>,
    #[serde(default)]
    pub phone_finished_mode: Option<FinishedMode>,
    #[serde(default)]
    pub phone_error_enabled: Option<bool>,
    /// Per-kind loudness; kinds left unset keep their stored choice.
    #[serde(default)]
    pub phone_loudness: Option<LoudnessOverrides>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StoredSubscription {
    pub device_id: String,
    pub endpoint: String,
    pub keys: PushSubscriptionKeys,
    pub needs_input: bool,
    pub finished_mode: FinishedMode,
    /// Error alerts are on unless the owner turned them off.
    #[serde(default = "default_true")]
    pub error_enabled: bool,
    #[serde(default)]
    pub loudness: LoudnessOverrides,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedPushStore {
    #[serde(default)]
    subscriptions: Vec<StoredSubscription>,
    /// iOS devices registered through APNs, keyed by device token.
    #[serde(default)]
    apns: Vec<crate::remote::apns::ApnsSubscription>,
    /// Session refs the owner muted: they stay in the panel and never push.
    #[serde(default)]
    muted_sessions: BTreeSet<String>,
    /// Per-device E2EE push seal keys (base64url/standard 32-byte key material).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    seal_keys: HashMap<String, String>,
    /// Per-grant monotonic sequence counters for E2EE sealed push envelopes.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    seal_seqs: HashMap<String, u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum PushStoreError {
    #[error("endpoint is not an accepted push service URL")]
    InvalidEndpoint,
    #[error("endpoint belongs to another device")]
    ForeignEndpoint,
    #[error("push store write failed: {0}")]
    Storage(#[from] std::io::Error),
}

/// Subscriptions keyed by endpoint, each owned by one paired device id.
#[derive(Debug, Default)]
pub struct PushStore {
    subscriptions: Mutex<HashMap<String, StoredSubscription>>,
    /// iOS tokens, keyed by the token itself so one device cannot register twice.
    apns: Mutex<HashMap<String, crate::remote::apns::ApnsSubscription>>,
    /// Locked only while `subscriptions` is held or alone, never the other way round.
    muted: Mutex<BTreeSet<String>>,
    /// Per-device E2EE push seal keys keyed by `device_id`.
    seal_keys: Mutex<HashMap<String, String>>,
    /// Per-grant monotonic sequence counters for sealed push envelopes.
    seal_seqs: Mutex<HashMap<String, u64>>,
    path: Option<PathBuf>,
    allow_loopback: std::sync::atomic::AtomicBool,
}

impl PushStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads the store at `path`; an unreadable or corrupt file starts empty and is logged.
    pub fn load(path: Option<PathBuf>) -> Self {
        let persisted = path.as_deref().and_then(|path| match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<PersistedPushStore>(&bytes)
                .map_err(|error| tracing::warn!("ignoring corrupt push store: {error}"))
                .ok(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!("push store unreadable: {error}");
                None
            }
        });
        let (stored, apns, muted, seal_keys, seal_seqs) = persisted
            .map(|store| {
                (
                    store.subscriptions,
                    store.apns,
                    store.muted_sessions,
                    store.seal_keys,
                    store.seal_seqs,
                )
            })
            .unwrap_or_default();
        let subscriptions = stored
            .into_iter()
            .map(|sub| (sub.endpoint.clone(), sub))
            .collect();
        let apns = apns
            .into_iter()
            .map(|sub| (sub.token.clone(), sub))
            .collect();
        Self {
            subscriptions: Mutex::new(subscriptions),
            apns: Mutex::new(apns),
            muted: Mutex::new(muted),
            seal_keys: Mutex::new(seal_keys),
            seal_seqs: Mutex::new(seal_seqs),
            path,
            allow_loopback: std::sync::atomic::AtomicBool::new(loopback_endpoints_allowed()),
        }
    }

    /// Lets tests subscribe a plain-http loopback endpoint: a local mock push service.
    #[cfg(test)]
    pub(crate) fn allow_loopback_endpoints(&self) {
        self.allow_loopback
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn persist(
        &self,
        subs: &HashMap<String, StoredSubscription>,
        apns: &HashMap<String, crate::remote::apns::ApnsSubscription>,
        muted: &BTreeSet<String>,
    ) -> std::io::Result<()> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        let mut subscriptions: Vec<_> = subs.values().cloned().collect();
        subscriptions.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
        let mut apns: Vec<_> = apns.values().cloned().collect();
        apns.sort_by(|a, b| a.token.cmp(&b.token));
        let seal_keys = self.seal_keys.lock().clone();
        let seal_seqs = self.seal_seqs.lock().clone();
        crate::remote::auth::write_private_json(
            path,
            &PersistedPushStore {
                subscriptions,
                apns,
                muted_sessions: muted.clone(),
                seal_keys,
                seal_seqs,
            },
        )
    }

    /// Registers or rotates the E2EE push seal key for `device_id`, resetting its sequence
    /// counter so the next sealed envelope begins cleanly at `seq = 1`.
    pub fn set_device_seal_key(
        &self,
        device_id: &str,
        seal_key_b64: Option<String>,
    ) -> Result<(), PushStoreError> {
        if let Some(ref key) = seal_key_b64 {
            crate::remote::push_seal::decode_key_b64(key)
                .map_err(|_| PushStoreError::InvalidEndpoint)?;
        }
        let subs = self.subscriptions.lock();
        let apns = self.apns.lock();
        let muted = self.muted.lock();
        {
            let mut keys = self.seal_keys.lock();
            let mut seqs = self.seal_seqs.lock();
            match seal_key_b64 {
                Some(key) => {
                    keys.insert(device_id.to_string(), key);
                    seqs.remove(device_id);
                }
                None => {
                    keys.remove(device_id);
                    seqs.remove(device_id);
                }
            }
        }
        self.persist(&subs, &apns, &muted)?;
        Ok(())
    }

    /// Returns the registered E2EE push seal key for `device_id`, if any.
    pub fn device_seal_key(&self, device_id: &str) -> Option<String> {
        self.seal_keys.lock().get(device_id).cloned()
    }

    /// Advances and returns the next monotonic sequence number (`1, 2, 3, ...`) for `device_id`.
    pub fn next_seal_seq(&self, device_id: &str) -> u64 {
        let mut seqs = self.seal_seqs.lock();
        let entry = seqs.entry(device_id.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    /// Mutates under the lock and persists; a failed write rolls the change back.
    fn mutate<T>(
        &self,
        change: impl FnOnce(&mut HashMap<String, StoredSubscription>) -> Result<T, PushStoreError>,
    ) -> Result<T, PushStoreError> {
        let mut subs = self.subscriptions.lock();
        let before = subs.clone();
        let result = change(&mut subs)?;
        if *subs != before {
            if let Err(error) = self.persist(&subs, &self.apns.lock(), &self.muted.lock()) {
                *subs = before;
                return Err(error.into());
            }
        }
        Ok(result)
    }

    /// Mutes or unmutes one session and persists; a failed write rolls the change back.
    /// Returns whether the set changed.
    pub fn set_session_muted(
        &self,
        session_ref: &str,
        muted: bool,
    ) -> Result<bool, PushStoreError> {
        let subs = self.subscriptions.lock();
        let mut set = self.muted.lock();
        let changed = if muted {
            set.insert(session_ref.to_string())
        } else {
            set.remove(session_ref)
        };
        if changed {
            if let Err(error) = self.persist(&subs, &self.apns.lock(), &set) {
                if muted {
                    set.remove(session_ref);
                } else {
                    set.insert(session_ref.to_string());
                }
                return Err(error.into());
            }
        }
        Ok(changed)
    }

    pub fn is_session_muted(&self, session_ref: &str) -> bool {
        self.muted.lock().contains(session_ref)
    }

    pub fn subscribe(
        &self,
        device_id: &str,
        request: PushSubscribeRequest,
    ) -> Result<(), PushStoreError> {
        validate_endpoint(
            &request.endpoint,
            self.allow_loopback
                .load(std::sync::atomic::Ordering::SeqCst),
        )?;
        self.mutate(|subs| {
            if subs
                .get(&request.endpoint)
                .is_some_and(|stored| stored.device_id != device_id)
            {
                return Err(PushStoreError::ForeignEndpoint);
            }
            // A re-subscribe refreshes keys; the error switch and loudness it does not carry stay.
            let previous = subs.get(&request.endpoint).cloned();
            subs.insert(
                request.endpoint.clone(),
                StoredSubscription {
                    device_id: device_id.to_string(),
                    endpoint: request.endpoint,
                    keys: request.keys,
                    needs_input: request.phone_needs_input,
                    finished_mode: request.phone_finished_mode,
                    error_enabled: previous.as_ref().is_none_or(|stored| stored.error_enabled),
                    loudness: previous.map(|stored| stored.loudness).unwrap_or_default(),
                },
            );
            Ok(())
        })
    }

    pub fn unsubscribe(&self, device_id: &str, endpoint: &str) -> Result<(), PushStoreError> {
        self.mutate(|subs| {
            if subs
                .get(endpoint)
                .is_some_and(|stored| stored.device_id != device_id)
            {
                return Err(PushStoreError::ForeignEndpoint);
            }
            subs.remove(endpoint);
            Ok(())
        })
    }

    /// Applies preferences to every subscription the device owns, Web Push and APNs; returns how
    /// many it has. One write: the two maps are what one owner action changes.
    pub fn set_preferences(
        &self,
        device_id: &str,
        prefs: &PushPreferences,
    ) -> Result<usize, PushStoreError> {
        self.mutate_both(|subs, apns| {
            let mut count = 0;
            for stored in subs
                .values_mut()
                .filter(|stored| stored.device_id == device_id)
            {
                if let Some(needs_input) = prefs.phone_needs_input {
                    stored.needs_input = needs_input;
                }
                if let Some(mode) = prefs.phone_finished_mode {
                    stored.finished_mode = mode;
                }
                if let Some(error_enabled) = prefs.phone_error_enabled {
                    stored.error_enabled = error_enabled;
                }
                if let Some(loudness) = &prefs.phone_loudness {
                    stored.loudness.merge(loudness);
                }
                count += 1;
            }
            // An iOS install has no Web Push subscription, so its only row is the APNs token,
            // and the same preferences apply to it.
            for stored in apns
                .values_mut()
                .filter(|stored| stored.device_id == device_id)
            {
                if let Some(needs_input) = prefs.phone_needs_input {
                    stored.needs_input = needs_input;
                }
                if let Some(mode) = prefs.phone_finished_mode {
                    stored.finished_mode = mode;
                }
                if let Some(error_enabled) = prefs.phone_error_enabled {
                    stored.error_enabled = error_enabled;
                }
                if let Some(loudness) = &prefs.phone_loudness {
                    stored.loudness.merge(loudness);
                }
                count += 1;
            }
            Ok(count)
        })
    }

    /// Drops every Web Push subscription the device owns, after the device itself was revoked.
    pub fn revoke_device(&self, device_id: &str) -> Result<(), PushStoreError> {
        self.mutate(|subs| {
            subs.retain(|_, stored| stored.device_id != device_id);
            Ok(())
        })
    }

    /// Drops every APNs token the device owns, after the device itself was revoked. Apple has no
    /// push endpoint to delete, so this row is the only record that the install is gone.
    pub fn revoke_apns_device(&self, device_id: &str) -> Result<(), PushStoreError> {
        self.mutate_apns(|apns| {
            apns.retain(|_, stored| stored.device_id != device_id);
            Ok(())
        })
    }

    /// Drops every subscription whose device `is_live` rejects (unpaired, revoked or expired).
    pub fn retain_devices(&self, is_live: impl Fn(&str) -> bool) -> Result<(), PushStoreError> {
        self.mutate(|subs| {
            subs.retain(|_, stored| is_live(&stored.device_id));
            Ok(())
        })
    }

    /// Drops a subscription the push service reported gone (404/410).
    pub fn remove_gone(&self, endpoint: &str) -> Result<(), PushStoreError> {
        self.mutate(|subs| {
            subs.remove(endpoint);
            Ok(())
        })
    }

    pub fn list_subscriptions(&self) -> Vec<StoredSubscription> {
        let mut subs: Vec<_> = self.subscriptions.lock().values().cloned().collect();
        subs.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
        subs
    }

    pub fn for_device(&self, device_id: &str) -> Vec<StoredSubscription> {
        self.list_subscriptions()
            .into_iter()
            .filter(|stored| stored.device_id == device_id)
            .collect()
    }

    /// Registers an APNs token for `device_id`. Re-registering the same token refreshes it
    /// instead of duplicating, and a token owned by another device is refused: a phone must not
    /// be able to steal another phone's alerts.
    ///
    /// Every path here takes `subscriptions` before `apns`; taking `apns` first would invert that
    /// order and deadlock against a concurrent Web Push write, which is what
    /// `concurrent_web_push_and_apns_writes_do_not_deadlock` guards. [`Self::mutate_both`] holds
    /// the order in one place so a new caller cannot pick a different one.
    fn mutate_apns<T>(
        &self,
        change: impl FnOnce(
            &mut HashMap<String, crate::remote::apns::ApnsSubscription>,
        ) -> Result<T, PushStoreError>,
    ) -> Result<T, PushStoreError> {
        self.mutate_both(|_, apns| change(apns))
    }

    /// Mutates the Web Push and APNs maps together, in the same lock order as [`Self::mutate`],
    /// and persists both in one write. Used where one owner action changes both transports; a
    /// failed write rolls both maps back, so the file never describes half the change.
    fn mutate_both<T>(
        &self,
        change: impl FnOnce(
            &mut HashMap<String, StoredSubscription>,
            &mut HashMap<String, crate::remote::apns::ApnsSubscription>,
        ) -> Result<T, PushStoreError>,
    ) -> Result<T, PushStoreError> {
        let mut subs = self.subscriptions.lock();
        let mut apns = self.apns.lock();
        let subs_before = subs.clone();
        let apns_before = apns.clone();
        let result = change(&mut subs, &mut apns)?;
        if *subs != subs_before || *apns != apns_before {
            if let Err(error) = self.persist(&subs, &apns, &self.muted.lock()) {
                *subs = subs_before;
                *apns = apns_before;
                return Err(error.into());
            }
        }
        Ok(result)
    }

    pub fn subscribe_apns(
        &self,
        device_id: &str,
        token: &str,
        environment: crate::remote::apns::ApnsEnvironment,
        needs_input: bool,
    ) -> Result<(), PushStoreError> {
        if !crate::remote::apns::ApnsSubscription::valid_token(token) {
            return Err(PushStoreError::InvalidEndpoint);
        }
        self.mutate_apns(|apns| {
            if apns
                .get(token)
                .is_some_and(|stored| stored.device_id != device_id)
            {
                return Err(PushStoreError::ForeignEndpoint);
            }
            let previous = apns.get(token).cloned();
            apns.insert(
                token.to_string(),
                crate::remote::apns::ApnsSubscription {
                    device_id: device_id.to_string(),
                    token: token.to_string(),
                    environment,
                    needs_input,
                    finished_mode: previous
                        .as_ref()
                        .map(|stored| stored.finished_mode)
                        .unwrap_or_default(),
                    error_enabled: previous.as_ref().is_none_or(|stored| stored.error_enabled),
                    loudness: previous.map(|stored| stored.loudness).unwrap_or_default(),
                },
            );
            Ok(())
        })
    }

    /// Drops an APNs token. Only its owner may remove it.
    pub fn unsubscribe_apns(&self, device_id: &str, token: &str) -> Result<(), PushStoreError> {
        self.mutate_apns(|apns| {
            if apns
                .get(token)
                .is_some_and(|stored| stored.device_id != device_id)
            {
                return Err(PushStoreError::ForeignEndpoint);
            }
            apns.remove(token);
            Ok(())
        })
    }

    pub fn list_apns(&self) -> Vec<crate::remote::apns::ApnsSubscription> {
        let mut subs: Vec<_> = self.apns.lock().values().cloned().collect();
        subs.sort_by(|a, b| a.token.cmp(&b.token));
        subs
    }

    pub fn apns_for_device(&self, device_id: &str) -> Vec<crate::remote::apns::ApnsSubscription> {
        self.list_apns()
            .into_iter()
            .filter(|stored| stored.device_id == device_id)
            .collect()
    }

    /// Drops a token APNs reported as unregistered.
    pub fn remove_gone_apns(&self, token: &str) -> Result<(), PushStoreError> {
        self.mutate_apns(|apns| {
            apns.remove(token);
            Ok(())
        })
    }

    /// Drops every APNs token whose device `is_live` rejects.
    pub fn retain_apns_devices(
        &self,
        is_live: impl Fn(&str) -> bool,
    ) -> Result<(), PushStoreError> {
        self.mutate_apns(|apns| {
            apns.retain(|_, stored| is_live(&stored.device_id));
            Ok(())
        })
    }
}

/// `FERRYX_PUSH_ALLOW_LOOPBACK_ENDPOINT=1`, honored only in debug builds.
fn loopback_endpoints_allowed() -> bool {
    let set = std::env::var("FERRYX_PUSH_ALLOW_LOOPBACK_ENDPOINT")
        .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    crate::remote::security_settings::insecure_env_effective(set, cfg!(debug_assertions), || false)
}

/// A push endpoint must be an https URL on a known browser push service, with no credentials,
/// fragment or custom port, so a paired device cannot point the daemon at internal services.
pub fn validate_endpoint(endpoint: &str, allow_loopback: bool) -> Result<url::Url, PushStoreError> {
    let url = url::Url::parse(endpoint).map_err(|_| PushStoreError::InvalidEndpoint)?;
    if endpoint.len() > 2048
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(PushStoreError::InvalidEndpoint);
    }
    let loopback_mock = allow_loopback
        && url.scheme() == "http"
        && matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback());
    if loopback_mock {
        return Ok(url);
    }
    let known_service = match url.host() {
        Some(url::Host::Domain(host)) => {
            let host = host.to_ascii_lowercase();
            PUSH_SERVICE_HOSTS
                .iter()
                .any(|service| host == *service || host.ends_with(&format!(".{service}")))
        }
        _ => false,
    };
    if url.scheme() != "https" || !known_service || url.port().is_some_and(|port| port != 443) {
        return Err(PushStoreError::InvalidEndpoint);
    }
    Ok(url)
}

/// Browser push services. An allowlist, not "any public name": a name can resolve to an
/// internal address, and the daemon must never be a request proxy for a paired device.
const PUSH_SERVICE_HOSTS: &[&str] = &[
    "fcm.googleapis.com",
    "push.apple.com",
    "push.services.mozilla.com",
    "notify.windows.com",
];

/// The VAPID private key, raw P-256 scalar in unpadded base64url, the form web-push expects.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VapidKeys {
    private_key: String,
    public_key: String,
}

impl VapidKeys {
    pub fn generate() -> Self {
        use base64::Engine;
        use jwt_simple::prelude::*;
        let pair = ES256KeyPair::generate();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        Self {
            private_key: b64.encode(pair.to_bytes()),
            public_key: b64.encode(pair.public_key().public_key().to_bytes_uncompressed()),
        }
    }

    /// Reads the key pair at `path`, or creates it there with owner-only permissions.
    pub fn load_or_create(path: Option<&std::path::Path>) -> std::io::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::generate());
        };
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let keys = Self::generate();
                crate::remote::auth::write_private_json(path, &keys)?;
                Ok(keys)
            }
            Err(error) => Err(error),
        }
    }

    /// Unpadded base64url uncompressed point: the `applicationServerKey` a browser subscribes with.
    pub fn public_key(&self) -> &str {
        &self.public_key
    }
}

/// How one send ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    Delivered,
    /// 404 or 410: the subscription is dead and has been deleted.
    Gone,
    Failed(String),
}

/// Keys, subscriptions and the async HTTP client.
pub struct PushService {
    pub store: PushStore,
    vapid_path: Option<PathBuf>,
    vapid: OnceLock<VapidKeys>,
    /// `None` means APNs is unconfigured; the flag stops a repeated env probe.
    apns: OnceLock<Option<crate::remote::apns::SharedApns>>,
    client: reqwest::Client,
}

impl PushService {
    /// `dir` is the auth store directory; `None` keeps everything in memory.
    pub fn new(dir: Option<&std::path::Path>) -> Self {
        Self::with_store(
            PushStore::load(dir.map(|dir| dir.join(PUSH_SUBSCRIPTIONS_FILE))),
            dir.map(|dir| dir.join(PUSH_VAPID_FILE)),
        )
    }

    pub fn with_store(store: PushStore, vapid_path: Option<PathBuf>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(SEND_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|error| {
                tracing::warn!("push client builder failed, using defaults: {error}");
                reqwest::Client::new()
            });
        Self {
            store,
            vapid_path,
            vapid: OnceLock::new(),
            apns: OnceLock::new(),
            client,
        }
    }

    /// The key pair, created on first use. Call from a blocking worker: it may touch disk.
    pub fn vapid_blocking(&self) -> std::io::Result<VapidKeys> {
        if let Some(keys) = self.vapid.get() {
            return Ok(keys.clone());
        }
        let keys = VapidKeys::load_or_create(self.vapid_path.as_deref())?;
        Ok(self.vapid.get_or_init(|| keys).clone())
    }

    pub async fn vapid(self: &Arc<Self>) -> Result<VapidKeys, String> {
        if let Some(keys) = self.vapid.get() {
            return Ok(keys.clone());
        }
        let service = Arc::clone(self);
        ferryx_foundation::blocking::run_blocking(move || {
            service.vapid_blocking().map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "VAPID key unavailable: {error}"
                ))
            })
        })
        .await
        .map_err(|error| error.message)
    }

    /// Encrypts and posts one message, deleting the subscription on 404/410. The payload passes
    /// the allowlist ([`AgentStateNotification::public`]) and carries the subscription's loudness.
    /// When the device has a registered E2EE seal key, the JSON body is sealed with AES-256-GCM
    /// and accompanied only by a generic scrubbed outer alert.
    pub async fn send(
        self: &Arc<Self>,
        sub: &StoredSubscription,
        notif: &AgentStateNotification,
    ) -> SendOutcome {
        let notif = notif.public();
        let loudness = notif.loudness(&sub.loudness);
        let sealed_payload = self.store.device_seal_key(&sub.device_id).map(|key_b64| {
            let seq = self.store.next_seal_seq(&sub.device_id);
            format_sealed_push_payload(&sub.device_id, &key_b64, seq, &notif, loudness)
        });
        let outcome = match self.vapid().await {
            Ok(vapid) => {
                let payload_result = match sealed_payload {
                    Some(res) => res,
                    None => format_agent_push_payload_with_loudness(&notif, loudness),
                };
                match payload_result
                    .and_then(|payload| encrypt_request_payload(&vapid, sub, &payload))
                {
                    Ok(request) => self.post(request).await,
                    Err(error) => SendOutcome::Failed(error),
                }
            }
            Err(error) => SendOutcome::Failed(error),
        };
        if outcome == SendOutcome::Gone {
            let service = Arc::clone(self);
            let endpoint = sub.endpoint.clone();
            let removed = ferryx_foundation::blocking::run_blocking(move || {
                service
                    .store
                    .remove_gone(&endpoint)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await;
            if let Err(error) = removed {
                tracing::warn!(
                    "dropping a gone push subscription failed: {}",
                    error.message
                );
            }
        }
        outcome
    }

    /// The APNs sender for `FERRYX_APNS_*`, probed once. `None` leaves web push as the only
    /// route, which is what every build without an Apple key does. Reading the configured `.p8`
    /// touches disk, so the probe runs on a blocking worker; the result is cached either way.
    pub async fn apns(self: &Arc<Self>) -> Option<crate::remote::apns::SharedApns> {
        if let Some(cached) = self.apns.get() {
            return cached.clone();
        }
        let service = Arc::clone(self);
        let probed =
            match ferryx_foundation::blocking::run_blocking(move || Ok(service.probe_apns())).await
            {
                Ok(sender) => sender,
                Err(error) => {
                    tracing::warn!("APNs probe failed: {}", error.message);
                    None
                }
            };
        self.apns.get_or_init(|| probed).clone()
    }

    /// Whether APNs is set up on this install: `Unconfigured` without `FERRYX_APNS_*`, which is
    /// the normal state of a third-party install (Web Push still works).
    pub async fn apns_status(self: &Arc<Self>) -> ApnsStatus {
        if self.apns().await.is_some() {
            ApnsStatus::Configured
        } else {
            ApnsStatus::Unconfigured
        }
    }

    /// The synchronous half of [`Self::apns`]: `FERRYX_APNS_*` plus the key file. Blocking only.
    fn probe_apns(&self) -> Option<crate::remote::apns::SharedApns> {
        match crate::remote::apns::ApnsSender::from_env(self.client.clone()) {
            Ok(sender) => sender.map(Arc::new),
            Err(error) => {
                tracing::warn!("APNs stays disabled: {error}");
                None
            }
        }
    }

    /// Test-only: installs the sender the env probe would have built, so a test can point APNs
    /// at a local mock instead of Apple. Must run before the first [`Self::apns`] call.
    #[cfg(test)]
    pub(crate) fn install_apns_for_test(&self, sender: crate::remote::apns::SharedApns) {
        let _ = self.apns.set(Some(sender));
    }

    /// Test-only: pins the probe to "not configured". Without it, a test asserting the
    /// unconfigured path would depend on the ambient `FERRYX_APNS_*` of the machine it runs on.
    #[cfg(test)]
    pub(crate) fn install_no_apns_for_test(&self) {
        let _ = self.apns.set(None);
    }

    /// Posts one APNs alert, dropping the token when Apple says it is dead.
    pub async fn send_apns(
        self: &Arc<Self>,
        sender: &crate::remote::apns::SharedApns,
        sub: &crate::remote::apns::ApnsSubscription,
        notif: &AgentStateNotification,
    ) -> SendOutcome {
        let notif = notif.public();
        let payload = crate::remote::apns::ApnsPayload::alert(
            &notif.title,
            &notif.body,
            notif.url.clone(),
            Some(notif.agent_id.clone()).filter(|id| !id.is_empty()),
            notif.loudness(&sub.loudness),
        );
        let outcome = sender.send(sub, &payload).await;
        if outcome == crate::remote::apns::ApnsOutcome::Gone {
            let service = Arc::clone(self);
            let token = sub.token.clone();
            let removed = ferryx_foundation::blocking::run_blocking(move || {
                service
                    .store
                    .remove_gone_apns(&token)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await;
            if let Err(error) = removed {
                tracing::warn!("dropping a dead APNs token failed: {}", error.message);
            }
            return SendOutcome::Gone;
        }
        match outcome {
            crate::remote::apns::ApnsOutcome::Delivered => SendOutcome::Delivered,
            crate::remote::apns::ApnsOutcome::Gone => SendOutcome::Gone,
            crate::remote::apns::ApnsOutcome::Failed(error) => SendOutcome::Failed(error),
        }
    }

    async fn post(&self, request: EncryptedRequest) -> SendOutcome {
        let mut builder = self.client.post(request.endpoint);
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        match builder.body(request.body).send().await {
            Ok(response) => match response.status().as_u16() {
                200..=299 => SendOutcome::Delivered,
                404 | 410 => SendOutcome::Gone,
                status => SendOutcome::Failed(format!("push service answered {status}")),
            },
            Err(error) => SendOutcome::Failed(format!("push request failed: {error}")),
        }
    }
}

/// The request web-push built, detached from its `http` crate version.
struct EncryptedRequest {
    endpoint: String,
    headers: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
}

/// Seals a scrubbed notification payload under `seal_key_b64` with AES-256-GCM + AAD,
/// returning a JSON envelope whose outer alert fields are strictly generic/scrubbed so push
/// relays never observe plaintext content.
pub fn format_sealed_push_payload(
    grant: &str,
    seal_key_b64: &str,
    seq: u64,
    notif: &AgentStateNotification,
    loudness: AlertLoudness,
) -> Result<String, String> {
    let key = crate::remote::push_seal::decode_key_b64(seal_key_b64)
        .map_err(|e| format!("invalid push seal key: {e}"))?;
    let inner = format_agent_push_payload_with_loudness(notif, loudness)?;
    let id = uuid::Uuid::new_v4().to_string();
    let skey =
        crate::remote::push_seal::structural_key(&notif.state, &notif.agent_id, &notif.state);
    let envelope = crate::remote::push_seal::seal_push_envelope(
        &key,
        grant,
        &id,
        &notif.state,
        seq,
        &skey,
        inner.as_bytes(),
    )
    .map_err(|e| format!("push sealing failed: {e}"))?;
    let outer_title = scrub_push_text("Ferryx");
    let outer_body = scrub_push_text(match notif.state.as_str() {
        "decision" => "New decision request",
        "error" => "Agent alert",
        "finished" => "Turn finished",
        _ => "New notification",
    });
    serde_json::to_string(&serde_json::json!({
        "v": envelope.v,
        "grant": envelope.grant,
        "id": envelope.id,
        "kind": envelope.kind,
        "seq": envelope.seq,
        "structural_key": envelope.structural_key,
        "nonce": envelope.nonce,
        "ct": envelope.ct,
        "alert": {
            "title": outer_title,
            "body": outer_body,
        },
        "loudness": loudness,
    }))
    .map_err(|e| e.to_string())
}

/// The aes128gcm-encrypted, VAPID-signed request web-push builds for a pre-formatted payload.
fn encrypt_request_payload(
    vapid: &VapidKeys,
    sub: &StoredSubscription,
    payload: &str,
) -> Result<EncryptedRequest, String> {
    let info = web_push::SubscriptionInfo::new(
        sub.endpoint.as_str(),
        sub.keys.p256dh.as_str(),
        sub.keys.auth.as_str(),
    );
    let signature = web_push::VapidSignatureBuilder::from_base64(&vapid.private_key, &info)
        .and_then(|mut builder| {
            builder.add_claim("sub", VAPID_SUBJECT);
            builder.build()
        })
        .map_err(|error| format!("VAPID signature failed: {error}"))?;
    let mut message = web_push::WebPushMessageBuilder::new(&info);
    message.set_ttl(PUSH_TTL_SECS);
    message.set_vapid_signature(signature);
    message.set_payload(web_push::ContentEncoding::Aes128Gcm, payload.as_bytes());
    let message = message
        .build()
        .map_err(|error| format!("push encryption failed: {error}"))?;
    let (parts, body) = web_push::request_builder::build_request::<Vec<u8>>(message).into_parts();
    Ok(EncryptedRequest {
        endpoint: parts.uri.to_string(),
        headers: parts
            .headers
            .iter()
            // reqwest sets the length of the body it sends itself.
            .filter(|(name, _)| name.as_str() != "content-length")
            .map(|(name, value)| (name.as_str().to_string(), value.as_bytes().to_vec()))
            .collect(),
        body,
    })
}

/// The aes128gcm-encrypted, VAPID-signed request web-push builds for this subscription.
#[cfg_attr(not(test), allow(dead_code))]
fn encrypt_request(
    vapid: &VapidKeys,
    sub: &StoredSubscription,
    notif: &AgentStateNotification,
    loudness: AlertLoudness,
) -> Result<EncryptedRequest, String> {
    let payload = format_agent_push_payload_with_loudness(notif, loudness)?;
    encrypt_request_payload(vapid, sub, &payload)
}

/// Whether APNs can send on this install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApnsStatus {
    Configured,
    Unconfigured,
}

impl ApnsStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ApnsStatus::Configured => "configured",
            ApnsStatus::Unconfigured => "unconfigured",
        }
    }
}

/// The phone alert kinds (policy A6): a new decision card, a finished turn, a session error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PushKind {
    Decision,
    Finished,
    Error,
}

impl PushKind {
    /// Whether a Web Push subscription wants this kind. `turn_duration_ms` is the daemon-measured
    /// length of the turn a `Finished` alert is for; an unknown length is not a long turn.
    pub fn wanted_by(self, sub: &StoredSubscription, turn_duration_ms: Option<u64>) -> bool {
        self.wanted(
            sub.needs_input,
            sub.finished_mode,
            sub.error_enabled,
            turn_duration_ms,
        )
    }

    /// [`Self::wanted_by`] for an APNs registration.
    pub fn wanted_by_apns(
        self,
        sub: &crate::remote::apns::ApnsSubscription,
        turn_duration_ms: Option<u64>,
    ) -> bool {
        self.wanted(
            sub.needs_input,
            sub.finished_mode,
            sub.error_enabled,
            turn_duration_ms,
        )
    }

    fn wanted(
        self,
        needs_input: bool,
        finished_mode: FinishedMode,
        error_enabled: bool,
        turn_duration_ms: Option<u64>,
    ) -> bool {
        match self {
            PushKind::Decision => needs_input,
            PushKind::Finished => match turn_duration_ms {
                Some(ms) => finished_mode.allows(Duration::from_millis(ms)),
                None => finished_mode == FinishedMode::EveryTurn,
            },
            PushKind::Error => error_enabled,
        }
    }

    /// The hub policy's name for this kind.
    pub fn alert_kind(self) -> ferryx_hub::supervisor::push_policy::AlertKind {
        use ferryx_hub::supervisor::push_policy::AlertKind;
        match self {
            PushKind::Decision => AlertKind::Decision,
            PushKind::Finished => AlertKind::Finished,
            PushKind::Error => AlertKind::Error,
        }
    }

    pub fn from_alert_kind(kind: ferryx_hub::supervisor::push_policy::AlertKind) -> Self {
        use ferryx_hub::supervisor::push_policy::AlertKind;
        match kind {
            AlertKind::Decision => PushKind::Decision,
            AlertKind::Finished => PushKind::Finished,
            AlertKind::Error => PushKind::Error,
        }
    }

    /// `Decision` is time-sensitive, `Error` active, `Finished` passive, unless the owner chose.
    pub fn default_loudness(self) -> AlertLoudness {
        self.alert_kind().default_loudness()
    }

    /// The notification `state` (the severity a client badges), independent of loudness.
    pub fn state(self) -> &'static str {
        match self {
            PushKind::Decision => "decision",
            PushKind::Finished => "finished",
            PushKind::Error => "error",
        }
    }
}

/// The single surface for one alert on one subscription (hub `push_policy`, see there).
pub fn arbitrate_alert_surface(
    presence: &RecipientPresence,
    desktop_focused: bool,
    kind: PushKind,
    already_dispatched: bool,
) -> AlertSurface {
    ferryx_hub::supervisor::push_policy::arbitrate_alert_surface(
        presence,
        desktop_focused,
        kind.alert_kind(),
        already_dispatched,
    )
}

/// The notification for a finished turn or a session error: one names its agent and worktree
/// and opens its session row; several held by the batch window collapse into one that opens
/// the session list. Nothing from the screen or the transcript is carried.
pub fn attention_notification(
    kind: PushKind,
    refs: &[String],
    agent: &str,
    worktree: Option<&str>,
) -> AgentStateNotification {
    let failed = kind == PushKind::Error;
    let (agent_id, agent_name, worktree, title, body, url) = match refs {
        [only] => (
            only.clone(),
            agent.to_string(),
            worktree.map(str::to_string),
            if failed {
                "Agent stopped with an error"
            } else {
                "Turn finished"
            }
            .to_string(),
            match worktree {
                Some(worktree) => format!("{agent} in {worktree}"),
                None => agent.to_string(),
            },
            ferryx_hub::supervisor::push_policy::session_deep_link(only),
        ),
        _ => (
            String::new(),
            "Ferryx".to_string(),
            None,
            if failed {
                "Agents stopped with errors"
            } else {
                "Turns finished"
            }
            .to_string(),
            if failed {
                format!("{} sessions stopped with an error", refs.len())
            } else {
                format!("{} sessions finished", refs.len())
            },
            ferryx_hub::supervisor::push_policy::SESSION_PANEL_DEEP_LINK.to_string(),
        ),
    };
    AgentStateNotification {
        agent_id,
        agent_name,
        worktree,
        state: kind.state().to_string(),
        title,
        body,
        url: Some(url),
    }
}

/// The notification for decision cards: one names its agent and worktree and opens its card;
/// several held back by the batch window collapse into one that opens the panel.
pub fn decision_notification(
    refs: &[String],
    agent: &str,
    worktree: Option<&str>,
) -> AgentStateNotification {
    let (agent_id, agent_name, worktree, title, body, url) = match refs {
        [only] => (
            only.clone(),
            agent.to_string(),
            worktree.map(str::to_string),
            "Decision needed".to_string(),
            match worktree {
                Some(worktree) => format!("{agent} in {worktree}"),
                None => agent.to_string(),
            },
            ferryx_hub::supervisor::push_policy::decision_deep_link(only),
        ),
        _ => (
            String::new(),
            "Ferryx".to_string(),
            None,
            "Decisions needed".to_string(),
            format!("{} sessions need a decision", refs.len()),
            ferryx_hub::supervisor::push_policy::PANEL_DEEP_LINK.to_string(),
        ),
    };
    AgentStateNotification {
        agent_id,
        agent_name,
        worktree,
        state: "decision".to_string(),
        title,
        body,
        url: Some(url),
    }
}

/// How long a desktop "focused" report stays believed. A GUI that stops reporting (crashed,
/// detached, asleep) must not silence the phone forever.
pub const DESKTOP_FOCUS_STALE: Duration = ferryx_hub::supervisor::push_policy::DESKTOP_FOCUS_STALE;

/// Whether the last desktop window-focus report still suppresses phone pushes at `now`.
pub fn desktop_focus_suppresses(
    report: Option<(bool, std::time::Instant)>,
    now: std::time::Instant,
) -> bool {
    report.is_some_and(|(focused, at)| {
        focused && now.saturating_duration_since(at) < DESKTOP_FOCUS_STALE
    })
}

#[cfg(test)]
#[path = "push_tests.rs"]
mod tests;
