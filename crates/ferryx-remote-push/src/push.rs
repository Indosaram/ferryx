//! Phone push: APNs registrations persisted per paired device, and the sender.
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

pub use ferryx_hub_proto::supervisor::push_policy::{
    AlertLoudness, AlertSurface, RecipientPresence, SuppressReason,
};
/// Stored next to the auth store.
pub const PUSH_SUBSCRIPTIONS_FILE: &str = "push-subscriptions.json";
/// A turn at least this long counts as long for `FinishedMode::LongTurns`.
pub const LONG_TURN: Duration = Duration::from_secs(60);
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
/// The push payload. `agent_id` is the backend session id (the session opened on tap). Nothing
/// from the terminal screen is carried: only the agent name, the worktree name and the state.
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
    let without_paths = ferryx_remote_core::browser_security::sanitize_public_string(&visible);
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

/// The notification plus its `loudness`, the plaintext a sealed envelope carries.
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

    /// Applies a JSON-patch loudness update: absent fields (`None`) preserve the stored override,
    /// explicit `null` (`Some(None)`) clears it back to default, and `Some(Some(v))` sets it.
    pub fn apply_patch(&mut self, patch: &LoudnessOverridesPatch) {
        if let Some(decision) = patch.decision {
            self.decision = decision;
        }
        if let Some(finished) = patch.finished {
            self.finished = finished;
        }
        if let Some(error) = patch.error {
            self.error = error;
        }
    }
}

fn deserialize_double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Wire patch for per-kind phone loudness overrides:
/// - absent key => `None` (preserve existing override)
/// - explicit JSON `null` => `Some(None)` (clear override back to default)
/// - explicit loudness => `Some(Some(value))` (set override)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoudnessOverridesPatch {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub decision: Option<Option<AlertLoudness>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub finished: Option<Option<AlertLoudness>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub error: Option<Option<AlertLoudness>>,
}

impl From<LoudnessOverrides> for LoudnessOverridesPatch {
    fn from(overrides: LoudnessOverrides) -> Self {
        Self {
            decision: overrides.decision.map(Some),
            finished: overrides.finished.map(Some),
            error: overrides.error.map(Some),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PushApnsSubscribeRequest {
    pub token: String,
    #[serde(default = "default_true")]
    pub phone_needs_input: bool,
    #[serde(default)]
    pub sandbox: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_finished_mode: Option<FinishedMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_error_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_loudness: Option<LoudnessOverridesPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_key_b64: Option<String>,
}

/// Body of `POST /api/push/preferences`. Absent fields keep their stored value; explicit `null`
/// on a `phoneLoudness` field clears that kind back to its default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushPreferences {
    #[serde(default)]
    pub phone_needs_input: Option<bool>,
    #[serde(default)]
    pub phone_finished_mode: Option<FinishedMode>,
    #[serde(default)]
    pub phone_error_enabled: Option<bool>,
    /// Per-kind loudness patch; absent kinds keep their stored choice, explicit `null` resets.
    #[serde(default)]
    pub phone_loudness: Option<LoudnessOverridesPatch>,
}

/// Unknown fields are ignored on load, so a file that still carries the retired browser
/// `subscriptions` list loads and drops it at the next write.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedPushStore {
    /// iOS devices registered through APNs, keyed by device token.
    #[serde(default)]
    apns: Vec<crate::apns::ApnsSubscription>,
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
    #[error("push token or seal key is not valid")]
    InvalidEndpoint,
    #[error("push token belongs to another device")]
    ForeignEndpoint,
    #[error("push store write failed: {0}")]
    Storage(#[from] std::io::Error),
}

/// High-water persistence stride for E2EE sealed push sequence numbers.
/// Persisting `next + SEAL_SEQ_PERSIST_STRIDE - 1` guarantees strict monotonicity across
/// crashes/restarts while amortizing atomic file writes by 64x.
pub(crate) const SEAL_SEQ_PERSIST_STRIDE: u64 = 64;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SealSeqState {
    /// Last sequence number issued in memory per device.
    current: HashMap<String, u64>,
    /// High-water floor already persisted to disk per device.
    persisted_floors: HashMap<String, u64>,
}

impl SealSeqState {
    fn from_persisted(persisted: HashMap<String, u64>) -> Self {
        Self {
            current: persisted.clone(),
            persisted_floors: persisted,
        }
    }

    fn remove(&mut self, device_id: &str) {
        self.current.remove(device_id);
        self.persisted_floors.remove(device_id);
    }

    fn retain(&mut self, mut is_live: impl FnMut(&str) -> bool) {
        self.current.retain(|device_id, _| is_live(device_id));
        self.persisted_floors
            .retain(|device_id, _| is_live(device_id));
    }

    fn persisted_snapshot(&self) -> HashMap<String, u64> {
        let mut out = self.persisted_floors.clone();
        for (device_id, &seq) in &self.current {
            out.entry(device_id.clone())
                .and_modify(|floor| *floor = (*floor).max(seq))
                .or_insert(seq);
        }
        out
    }
}

/// APNs registrations, each owned by one paired device id.
#[derive(Debug, Default)]
pub struct PushStore {
    /// iOS tokens, keyed by the token itself so one device cannot register twice.
    apns: Mutex<HashMap<String, crate::apns::ApnsSubscription>>,
    /// Locked only while `apns` is held or alone, never the other way round.
    muted: Mutex<BTreeSet<String>>,
    /// Per-device E2EE push seal keys keyed by `device_id`.
    seal_keys: Mutex<HashMap<String, String>>,
    /// Per-grant monotonic sequence counters and persisted high-water floors for sealed envelopes.
    seal_seqs: Mutex<SealSeqState>,
    path: Option<PathBuf>,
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
        let (apns, muted, seal_keys, seal_seqs) = persisted
            .map(|store| {
                (
                    store.apns,
                    store.muted_sessions,
                    store.seal_keys,
                    store.seal_seqs,
                )
            })
            .unwrap_or_default();
        let apns = apns
            .into_iter()
            .map(|sub| (sub.token.clone(), sub))
            .collect();
        Self {
            apns: Mutex::new(apns),
            muted: Mutex::new(muted),
            seal_keys: Mutex::new(seal_keys),
            seal_seqs: Mutex::new(SealSeqState::from_persisted(seal_seqs)),
            path,
        }
    }

    fn persist_locked(
        &self,
        apns: &HashMap<String, crate::apns::ApnsSubscription>,
        muted: &BTreeSet<String>,
        seal_keys: &HashMap<String, String>,
        seal_seqs: &SealSeqState,
    ) -> std::io::Result<()> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        let mut apns: Vec<_> = apns.values().cloned().collect();
        apns.sort_by(|a, b| a.token.cmp(&b.token));
        ferryx_foundation::remote_paths::write_private_json(
            path,
            &PersistedPushStore {
                apns,
                muted_sessions: muted.clone(),
                seal_keys: seal_keys.clone(),
                seal_seqs: seal_seqs.persisted_snapshot(),
            },
        )
    }

    fn persist(
        &self,
        apns: &HashMap<String, crate::apns::ApnsSubscription>,
        muted: &BTreeSet<String>,
    ) -> std::io::Result<()> {
        let seal_keys = self.seal_keys.lock();
        let seal_seqs = self.seal_seqs.lock();
        self.persist_locked(apns, muted, &seal_keys, &seal_seqs)
    }

    /// Registers or rotates the E2EE push seal key for `device_id`. If the key changed, its
    /// sequence counter resets so the next sealed envelope begins cleanly at `seq = 1`; if the
    /// same key is re-uploaded, the existing monotonic sequence floor is preserved.
    pub fn set_device_seal_key(
        &self,
        device_id: &str,
        seal_key_b64: Option<String>,
    ) -> Result<(), PushStoreError> {
        use base64::Engine as _;
        let normalized = match seal_key_b64 {
            Some(ref key) => {
                let decoded = ferryx_remote_core::push_seal::decode_key_b64(key)
                    .map_err(|_| PushStoreError::InvalidEndpoint)?;
                Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(decoded.as_ref()))
            }
            None => None,
        };
        let apns = self.apns.lock();
        let muted = self.muted.lock();
        let prev_keys;
        let prev_seqs;
        {
            let mut keys = self.seal_keys.lock();
            let mut seqs = self.seal_seqs.lock();
            prev_keys = keys.clone();
            prev_seqs = seqs.clone();
            match normalized {
                Some(key) => {
                    let unchanged = keys.get(device_id).is_some_and(|existing| existing == &key);
                    keys.insert(device_id.to_string(), key);
                    if !unchanged {
                        seqs.remove(device_id);
                    }
                }
                None => {
                    keys.remove(device_id);
                    seqs.remove(device_id);
                }
            }
        }
        if let Err(error) = self.persist(&apns, &muted) {
            *self.seal_keys.lock() = prev_keys;
            *self.seal_seqs.lock() = prev_seqs;
            return Err(error.into());
        }
        Ok(())
    }

    /// Returns the registered E2EE push seal key for `device_id`, if any.
    pub fn device_seal_key(&self, device_id: &str) -> Option<String> {
        self.seal_keys.lock().get(device_id).cloned()
    }

    /// Advances, persists (amortized across [`SEAL_SEQ_PERSIST_STRIDE`] high-water floors), and
    /// returns the next monotonic sequence number (`1, 2, 3, ...`) for `device_id` so daemon
    /// restarts never reuse a sequence number. Fails closed (rolling back the in-memory increment
    /// and floor advance) if persistence fails.
    pub fn next_seal_seq(&self, device_id: &str) -> Result<u64, PushStoreError> {
        // Fast path: advance strictly in memory when `next` is still within the already-persisted
        // high-water floor, avoiding `apns`/`muted` contention and atomic disk writes.
        {
            let mut seqs = self.seal_seqs.lock();
            let current = seqs.current.get(device_id).copied().unwrap_or(0);
            let floor = seqs.persisted_floors.get(device_id).copied().unwrap_or(0);
            let next = current.saturating_add(1);
            if next <= floor {
                seqs.current.insert(device_id.to_string(), next);
                return Ok(next);
            }
        }

        // Slow path: acquire locks in canonical order (`apns -> muted -> seal_keys -> seal_seqs`)
        // and persist a new high-water mark (`next + SEAL_SEQ_PERSIST_STRIDE - 1`).
        let apns = self.apns.lock();
        let muted = self.muted.lock();
        let seal_keys = self.seal_keys.lock();
        let mut seqs = self.seal_seqs.lock();

        let prev_current = seqs.current.get(device_id).copied();
        let prev_floor = seqs.persisted_floors.get(device_id).copied();
        let current = prev_current.unwrap_or(0);
        let floor = prev_floor.unwrap_or(0);
        let next = current.saturating_add(1);
        if next <= floor {
            // Another caller advanced the persisted floor while we waited for locks.
            seqs.current.insert(device_id.to_string(), next);
            return Ok(next);
        }

        let new_floor = next.saturating_add(SEAL_SEQ_PERSIST_STRIDE - 1);
        seqs.current.insert(device_id.to_string(), next);
        seqs.persisted_floors
            .insert(device_id.to_string(), new_floor);

        if let Err(error) = self.persist_locked(&apns, &muted, &seal_keys, &seqs) {
            match prev_current {
                Some(prev) => {
                    seqs.current.insert(device_id.to_string(), prev);
                }
                None => {
                    seqs.current.remove(device_id);
                }
            }
            match prev_floor {
                Some(prev) => {
                    seqs.persisted_floors.insert(device_id.to_string(), prev);
                }
                None => {
                    seqs.persisted_floors.remove(device_id);
                }
            }
            return Err(error.into());
        }
        Ok(next)
    }

    /// Snapshot of all muted session refs in the store.
    pub fn muted_sessions(&self) -> Vec<String> {
        self.muted.lock().iter().cloned().collect()
    }

    /// Mutes or unmutes one session and persists; a failed write rolls the change back.
    /// Returns whether the set changed.
    pub fn set_session_muted(
        &self,
        session_ref: &str,
        muted: bool,
    ) -> Result<bool, PushStoreError> {
        let apns = self.apns.lock();
        let mut set = self.muted.lock();
        let changed = if muted {
            set.insert(session_ref.to_string())
        } else {
            set.remove(session_ref)
        };
        if changed {
            if let Err(error) = self.persist(&apns, &set) {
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

    /// Applies preferences to every registration the device owns; returns how many it has.
    pub fn set_preferences(
        &self,
        device_id: &str,
        prefs: &PushPreferences,
    ) -> Result<usize, PushStoreError> {
        self.mutate_apns(|apns| {
            let mut count = 0;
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
                    stored.loudness.apply_patch(loudness);
                }
                count += 1;
            }
            Ok(count)
        })
    }

    /// Drops every APNs token owned by `device_id` when the user disables phone alerts while the
    /// device remains paired. Preserves `seal_keys` and `seal_seqs` so re-enabling alerts with
    /// the same seal key keeps sequence numbers monotonic with the mobile `SeqLedger`.
    pub fn unsubscribe_apns_device(&self, device_id: &str) -> Result<(), PushStoreError> {
        self.mutate_apns(|apns| {
            apns.retain(|_, stored| stored.device_id != device_id);
            Ok(())
        })
    }

    /// Drops every APNs token and E2EE seal state (`seal_keys`, `seal_seqs`) the device owns,
    /// after the device itself was revoked. Apple has no push endpoint to delete, so this row is
    /// the only record that the install is gone.
    pub fn revoke_apns_device(&self, device_id: &str) -> Result<(), PushStoreError> {
        let mut apns = self.apns.lock();
        let muted = self.muted.lock();
        let mut seal_keys = self.seal_keys.lock();
        let mut seal_seqs = self.seal_seqs.lock();

        let prev_apns = apns.clone();
        let prev_keys = seal_keys.clone();
        let prev_seqs = seal_seqs.clone();

        apns.retain(|_, stored| stored.device_id != device_id);
        seal_keys.remove(device_id);
        seal_seqs.remove(device_id);

        if *apns != prev_apns || *seal_keys != prev_keys || *seal_seqs != prev_seqs {
            if let Err(error) = self.persist_locked(&apns, &muted, &seal_keys, &seal_seqs) {
                *apns = prev_apns;
                *seal_keys = prev_keys;
                *seal_seqs = prev_seqs;
                return Err(error.into());
            }
        }
        Ok(())
    }

    /// Mutates the APNs map under its lock and persists; a failed write rolls the change back.
    fn mutate_apns<T>(
        &self,
        change: impl FnOnce(
            &mut HashMap<String, crate::apns::ApnsSubscription>,
        ) -> Result<T, PushStoreError>,
    ) -> Result<T, PushStoreError> {
        let mut apns = self.apns.lock();
        let before = apns.clone();
        let result = change(&mut apns)?;
        if *apns != before {
            if let Err(error) = self.persist(&apns, &self.muted.lock()) {
                *apns = before;
                return Err(error.into());
            }
        }
        Ok(result)
    }

    /// Atomically registers an APNs token for `device_id` (enforcing a single active token per
    /// device by replacing any prior token owned by `device_id`), applies optional preference
    /// overrides (preserving existing preferences/loudness across token rotation when omitted),
    /// and optionally updates the device's E2EE seal key in a single lock acquisition and single
    /// persist. Rolls back all maps atomically on any storage error.
    pub fn subscribe_apns_with_options(
        &self,
        device_id: &str,
        token: &str,
        environment: crate::apns::ApnsEnvironment,
        needs_input: bool,
        preferences: Option<&PushPreferences>,
        seal_key_b64: Option<Option<String>>,
    ) -> Result<(), PushStoreError> {
        if !crate::apns::ApnsSubscription::valid_token(token) {
            return Err(PushStoreError::InvalidEndpoint);
        }
        let normalized_seal_key = match seal_key_b64 {
            Some(Some(ref key)) => {
                use base64::Engine as _;
                let decoded = ferryx_remote_core::push_seal::decode_key_b64(key)
                    .map_err(|_| PushStoreError::InvalidEndpoint)?;
                Some(Some(
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(decoded.as_ref()),
                ))
            }
            Some(None) => Some(None),
            None => None,
        };

        let mut apns = self.apns.lock();
        let muted = self.muted.lock();
        let mut seal_keys = self.seal_keys.lock();
        let mut seal_seqs = self.seal_seqs.lock();

        if apns
            .get(token)
            .is_some_and(|stored| stored.device_id != device_id)
        {
            return Err(PushStoreError::ForeignEndpoint);
        }

        let prev_apns = apns.clone();
        let prev_keys = seal_keys.clone();
        let prev_seqs = seal_seqs.clone();

        let previous = apns.get(token).cloned().or_else(|| {
            apns.values()
                .filter(|stored| stored.device_id == device_id)
                .min_by(|a, b| a.token.cmp(&b.token))
                .cloned()
        });
        apns.retain(|_, stored| stored.device_id != device_id);
        let mut sub = crate::apns::ApnsSubscription {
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
        };
        if let Some(prefs) = preferences {
            if let Some(needs_input) = prefs.phone_needs_input {
                sub.needs_input = needs_input;
            }
            if let Some(mode) = prefs.phone_finished_mode {
                sub.finished_mode = mode;
            }
            if let Some(error_enabled) = prefs.phone_error_enabled {
                sub.error_enabled = error_enabled;
            }
            if let Some(loudness) = &prefs.phone_loudness {
                sub.loudness.apply_patch(loudness);
            }
        }
        apns.insert(token.to_string(), sub);

        if let Some(seal_update) = normalized_seal_key {
            match seal_update {
                Some(key) => {
                    let unchanged = seal_keys
                        .get(device_id)
                        .is_some_and(|existing| existing == &key);
                    seal_keys.insert(device_id.to_string(), key);
                    if !unchanged {
                        seal_seqs.remove(device_id);
                    }
                }
                None => {
                    seal_keys.remove(device_id);
                    seal_seqs.remove(device_id);
                }
            }
        }

        if *apns != prev_apns || *seal_keys != prev_keys || *seal_seqs != prev_seqs {
            if let Err(error) = self.persist_locked(&apns, &muted, &seal_keys, &seal_seqs) {
                *apns = prev_apns;
                *seal_keys = prev_keys;
                *seal_seqs = prev_seqs;
                return Err(error.into());
            }
        }
        Ok(())
    }

    /// Registers an APNs token for `device_id`. Replacing any prior token owned by `device_id`
    /// keeps a single active token per device, and a token owned by another device is refused: a
    /// phone must not be able to steal another phone's alerts.
    pub fn subscribe_apns(
        &self,
        device_id: &str,
        token: &str,
        environment: crate::apns::ApnsEnvironment,
        needs_input: bool,
    ) -> Result<(), PushStoreError> {
        self.subscribe_apns_with_options(device_id, token, environment, needs_input, None, None)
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

    pub fn list_apns(&self) -> Vec<crate::apns::ApnsSubscription> {
        let mut subs: Vec<_> = self.apns.lock().values().cloned().collect();
        subs.sort_by(|a, b| a.token.cmp(&b.token));
        subs
    }

    pub fn apns_for_device(&self, device_id: &str) -> Vec<crate::apns::ApnsSubscription> {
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

    /// Drops every APNs token and E2EE seal state (`seal_keys`, `seal_seqs`) whose device
    /// `is_live` rejects.
    pub fn retain_apns_devices(
        &self,
        is_live: impl Fn(&str) -> bool,
    ) -> Result<(), PushStoreError> {
        let mut apns = self.apns.lock();
        let muted = self.muted.lock();
        let mut seal_keys = self.seal_keys.lock();
        let mut seal_seqs = self.seal_seqs.lock();

        let prev_apns = apns.clone();
        let prev_keys = seal_keys.clone();
        let prev_seqs = seal_seqs.clone();

        apns.retain(|_, stored| is_live(&stored.device_id));
        seal_keys.retain(|device_id, _| is_live(device_id));
        seal_seqs.retain(|device_id, _| is_live(device_id));

        if *apns != prev_apns || *seal_keys != prev_keys || *seal_seqs != prev_seqs {
            if let Err(error) = self.persist_locked(&apns, &muted, &seal_keys, &seal_seqs) {
                *apns = prev_apns;
                *seal_keys = prev_keys;
                *seal_seqs = prev_seqs;
                return Err(error.into());
            }
        }
        Ok(())
    }
}

/// How one send ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    Delivered,
    /// APNs reported the token dead; it has been deleted.
    Gone,
    Failed(String),
}

/// Registrations and the async HTTP client.
pub struct PushService {
    pub store: PushStore,
    /// `None` means APNs is unconfigured; the flag stops a repeated env probe.
    apns: OnceLock<Option<crate::apns::SharedApns>>,
    client: reqwest::Client,
}

impl PushService {
    /// `dir` is the auth store directory; `None` keeps everything in memory.
    pub fn new(dir: Option<&std::path::Path>) -> Self {
        Self::with_store(PushStore::load(
            dir.map(|dir| dir.join(PUSH_SUBSCRIPTIONS_FILE)),
        ))
    }

    pub fn with_store(store: PushStore) -> Self {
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
            apns: OnceLock::new(),
            client,
        }
    }

    /// The APNs sender for `FERRYX_APNS_*`, probed once. `None` means no phone alert can be
    /// sent, which is what every build without an Apple key does. Reading the configured `.p8`
    /// touches disk, so the probe runs on a blocking worker; the result is cached either way.
    pub async fn apns(self: &Arc<Self>) -> Option<crate::apns::SharedApns> {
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
    /// the normal state of a third-party install.
    pub async fn apns_status(self: &Arc<Self>) -> ApnsStatus {
        if self.apns().await.is_some() {
            ApnsStatus::Configured
        } else {
            ApnsStatus::Unconfigured
        }
    }

    /// The synchronous half of [`Self::apns`]: `FERRYX_APNS_*` plus the key file. Blocking only.
    fn probe_apns(&self) -> Option<crate::apns::SharedApns> {
        match crate::apns::ApnsSender::from_env(self.client.clone()) {
            Ok(sender) => sender.map(Arc::new),
            Err(error) => {
                tracing::warn!("APNs stays disabled: {error}");
                None
            }
        }
    }

    /// Test-only: installs the sender the env probe would have built, so a test can point APNs
    /// at a local mock instead of Apple. Must run before the first [`Self::apns`] call.
    #[doc(hidden)]
    pub fn install_apns_for_test(&self, sender: crate::apns::SharedApns) {
        let _ = self.apns.set(Some(sender));
    }

    /// Test-only: pins the probe to "not configured". Without it, a test asserting the
    /// unconfigured path would depend on the ambient `FERRYX_APNS_*` of the machine it runs on.
    #[doc(hidden)]
    pub fn install_no_apns_for_test(&self) {
        let _ = self.apns.set(None);
    }

    async fn allocate_seal_seq(self: &Arc<Self>, device_id: &str) -> Result<u64, String> {
        let service = Arc::clone(self);
        let device_id = device_id.to_string();
        ferryx_foundation::blocking::run_blocking(move || {
            service
                .store
                .next_seal_seq(&device_id)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| error.message)
    }

    pub(crate) async fn dispatch_apns_payload(
        self: &Arc<Self>,
        sender: &crate::apns::SharedApns,
        sub: &crate::apns::ApnsSubscription,
        payload: &crate::apns::ApnsPayload,
    ) -> SendOutcome {
        let outcome = crate::apns::send(sender, sub, payload).await;
        if outcome == crate::apns::ApnsOutcome::Gone {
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
            crate::apns::ApnsOutcome::Delivered => SendOutcome::Delivered,
            crate::apns::ApnsOutcome::Gone => SendOutcome::Gone,
            crate::apns::ApnsOutcome::Failed(error) => SendOutcome::Failed(error),
        }
    }

    /// Prepares the wire APNs payload for `sub`, allocating and persisting the next monotonic
    /// `seal_seq` and sealing into an E2EE `SealedEnvelope` when `sub.device_id` has a key.
    pub(crate) async fn prepare_apns_payload_with_options(
        self: &Arc<Self>,
        sub: &crate::apns::ApnsSubscription,
        notif: &AgentStateNotification,
        loudness: AlertLoudness,
        structural_key: &str,
    ) -> Result<crate::apns::ApnsPayload, String> {
        let notif = notif.public();
        if let Some(seal_key_b64) = self.store.device_seal_key(&sub.device_id) {
            let key = ferryx_remote_core::push_seal::decode_key_b64(&seal_key_b64)
                .map_err(|error| format!("invalid push seal key: {error}"))?;
            let wire_skey =
                ferryx_remote_core::push_seal::opaque_structural_key(&key, structural_key);
            let seq = self.allocate_seal_seq(&sub.device_id).await?;
            let inner = format_agent_push_payload_with_loudness(&notif, loudness)?;
            let id = uuid::Uuid::new_v4().to_string();
            let envelope = ferryx_remote_core::push_seal::seal_push_envelope(
                &key,
                &sub.device_id,
                &id,
                &notif.state,
                seq,
                &wire_skey,
                inner.as_bytes(),
            )
            .map_err(|error| format!("push sealing failed: {error}"))?;
            Ok(crate::apns::ApnsPayload::sealed(envelope, loudness))
        } else {
            Ok(crate::apns::ApnsPayload::alert(
                &notif.title,
                &notif.body,
                notif.url.clone(),
                Some(notif.agent_id.clone()).filter(|id| !id.is_empty()),
                loudness,
            ))
        }
    }

    /// Prepares a silent `kind: "clear"` sealed payload for `sub`, returning `Ok(None)` when the
    /// device has no registered seal key.
    pub(crate) async fn prepare_clear_apns_payload(
        self: &Arc<Self>,
        sub: &crate::apns::ApnsSubscription,
        structural_key: &str,
    ) -> Result<Option<crate::apns::ApnsPayload>, String> {
        let Some(seal_key_b64) = self.store.device_seal_key(&sub.device_id) else {
            return Ok(None);
        };
        let key = ferryx_remote_core::push_seal::decode_key_b64(&seal_key_b64)
            .map_err(|error| format!("invalid push seal key: {error}"))?;
        let wire_skey = ferryx_remote_core::push_seal::opaque_structural_key(&key, structural_key);
        let seq = self.allocate_seal_seq(&sub.device_id).await?;
        let id = uuid::Uuid::new_v4().to_string();
        let envelope = ferryx_remote_core::push_seal::seal_push_envelope(
            &key,
            &sub.device_id,
            &id,
            "clear",
            seq,
            &wire_skey,
            br#"{"state":"clear"}"#,
        )
        .map_err(|error| format!("push clear sealing failed: {error}"))?;
        Ok(Some(crate::apns::ApnsPayload::clear(envelope)))
    }

    /// Posts one APNs alert, sealing into an E2EE `SealedEnvelope` when `sub.device_id` has a
    /// registered seal key, and dropping the token when Apple says it is dead.
    pub async fn send_apns(
        self: &Arc<Self>,
        sender: &crate::apns::SharedApns,
        sub: &crate::apns::ApnsSubscription,
        notif: &AgentStateNotification,
    ) -> SendOutcome {
        let loudness = notif.loudness(&sub.loudness);
        let skey = ferryx_remote_core::push_seal::structural_key(
            &notif.state,
            &notif.agent_id,
            &notif.state,
        );
        self.send_apns_with_options(sender, sub, notif, loudness, &skey)
            .await
    }

    /// Posts one APNs alert with explicit `loudness` and `structural_key`, sealing when a
    /// per-device seal key is registered.
    pub async fn send_apns_with_options(
        self: &Arc<Self>,
        sender: &crate::apns::SharedApns,
        sub: &crate::apns::ApnsSubscription,
        notif: &AgentStateNotification,
        loudness: AlertLoudness,
        structural_key: &str,
    ) -> SendOutcome {
        let payload = match self
            .prepare_apns_payload_with_options(sub, notif, loudness, structural_key)
            .await
        {
            Ok(payload) => payload,
            Err(error) => return SendOutcome::Failed(error),
        };
        self.dispatch_apns_payload(sender, sub, &payload).await
    }

    /// Dispatches a silent `kind: "clear"` sealed push to `sub` instructing the mobile NSE to
    /// withdraw delivered notifications matching `structural_key`. Returns `Delivered` as a
    /// no-op if the device has no registered seal key.
    pub async fn send_clear_apns(
        self: &Arc<Self>,
        sender: &crate::apns::SharedApns,
        sub: &crate::apns::ApnsSubscription,
        structural_key: &str,
    ) -> SendOutcome {
        let payload = match self.prepare_clear_apns_payload(sub, structural_key).await {
            Ok(Some(payload)) => payload,
            Ok(None) => return SendOutcome::Delivered,
            Err(error) => return SendOutcome::Failed(error),
        };
        self.dispatch_apns_payload(sender, sub, &payload).await
    }
}

/// Seals a scrubbed [`AgentStateNotification`] (carrying canonical `"url"` and `"loudness"`)
/// into a [`SealedEnvelope`](ferryx_remote_core::push_seal::SealedEnvelope) for `grant`.
pub fn seal_payload(
    grant: &str,
    seal_key_b64: &str,
    seq: u64,
    notif: &AgentStateNotification,
    loudness: AlertLoudness,
    structural_key: &str,
) -> Result<ferryx_remote_core::push_seal::SealedEnvelope, String> {
    let key = ferryx_remote_core::push_seal::decode_key_b64(seal_key_b64)
        .map_err(|e| format!("invalid push seal key: {e}"))?;
    let inner = format_agent_push_payload_with_loudness(notif, loudness)?;
    let id = uuid::Uuid::new_v4().to_string();
    ferryx_remote_core::push_seal::seal_push_envelope(
        &key,
        grant,
        &id,
        &notif.state,
        seq,
        structural_key,
        inner.as_bytes(),
    )
    .map_err(|e| format!("push sealing failed: {e}"))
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
    let key = ferryx_remote_core::push_seal::decode_key_b64(seal_key_b64)
        .map_err(|e| format!("invalid push seal key: {e}"))?;
    let inner = format_agent_push_payload_with_loudness(notif, loudness)?;
    let id = uuid::Uuid::new_v4().to_string();
    let skey =
        ferryx_remote_core::push_seal::structural_key(&notif.state, &notif.agent_id, &notif.state);
    let wire_skey = ferryx_remote_core::push_seal::opaque_structural_key(&key, &skey);
    let envelope = ferryx_remote_core::push_seal::seal_push_envelope(
        &key,
        grant,
        &id,
        &notif.state,
        seq,
        &wire_skey,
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
    /// Whether an APNs registration wants this kind. `turn_duration_ms` is the daemon-measured
    /// length of the turn a `Finished` alert is for; an unknown length is not a long turn.
    pub fn wanted_by_apns(
        self,
        sub: &crate::apns::ApnsSubscription,
        turn_duration_ms: Option<u64>,
    ) -> bool {
        match self {
            PushKind::Decision => sub.needs_input,
            PushKind::Finished => match turn_duration_ms {
                Some(ms) => sub.finished_mode.allows(Duration::from_millis(ms)),
                None => sub.finished_mode == FinishedMode::EveryTurn,
            },
            PushKind::Error => sub.error_enabled,
        }
    }

    /// The hub policy's name for this kind.
    pub fn alert_kind(self) -> ferryx_hub_proto::supervisor::push_policy::AlertKind {
        use ferryx_hub_proto::supervisor::push_policy::AlertKind;
        match self {
            PushKind::Decision => AlertKind::Decision,
            PushKind::Finished => AlertKind::Finished,
            PushKind::Error => AlertKind::Error,
        }
    }

    pub fn from_alert_kind(kind: ferryx_hub_proto::supervisor::push_policy::AlertKind) -> Self {
        use ferryx_hub_proto::supervisor::push_policy::AlertKind;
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
    ferryx_hub_proto::supervisor::push_policy::arbitrate_alert_surface(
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
            ferryx_hub_proto::supervisor::push_policy::session_deep_link(only),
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
            ferryx_hub_proto::supervisor::push_policy::SESSION_PANEL_DEEP_LINK.to_string(),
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
            ferryx_hub_proto::supervisor::push_policy::decision_deep_link(only),
        ),
        _ => (
            String::new(),
            "Ferryx".to_string(),
            None,
            "Decisions needed".to_string(),
            format!("{} sessions need a decision", refs.len()),
            ferryx_hub_proto::supervisor::push_policy::PANEL_DEEP_LINK.to_string(),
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
pub const DESKTOP_FOCUS_STALE: Duration =
    ferryx_hub_proto::supervisor::push_policy::DESKTOP_FOCUS_STALE;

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
#[path = "push_unit_tests.rs"]
mod tests;
