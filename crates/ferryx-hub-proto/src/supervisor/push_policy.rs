//! Pure phone-push policy (filter, mute, dedupe, batch-window and surface arbitration).

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::panel_contract::{
    AttentionAxes, AttentionCompletion, AttentionDemand, AttentionGroup, AttentionRead, Escalation,
    SessionRef,
};
use super::BATCH_WINDOW_SECS;

/// Batch window for decision pushes.
pub const DECISION_BATCH_WINDOW: Duration = Duration::from_secs(BATCH_WINDOW_SECS as u64);

/// How long a "this client shows the panel" report stays believed.
pub const PANEL_PRESENCE_STALE: Duration = Duration::from_secs(120);

/// How long a desktop "focused" report stays believed.
pub const DESKTOP_FOCUS_STALE: Duration = Duration::from_secs(120);

const TRACKED_SESSIONS: usize = 1024;
const TRACKED_SURFACES: usize = 4096;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The path a decision push opens: the panel on that session's card.
pub fn decision_deep_link(session_ref: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(session_ref.as_bytes()).collect();
    format!("/?panel=decision&session={encoded}")
}

/// The path that opens the panel without naming one card.
pub const PANEL_DEEP_LINK: &str = "/?panel=decision";

/// The path a finished or failed session alert opens: the panel on that session's row.
pub fn session_deep_link(session_ref: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(session_ref.as_bytes()).collect();
    format!("/?panel=session&session={encoded}")
}

/// The path that opens the session list without naming one row.
pub const SESSION_PANEL_DEEP_LINK: &str = "/?panel=session";

/// The path a supervisor chat push opens: that thread in the chat panel.
/// A pane session's message.
pub fn pane_chat_deep_link(session: &str, request_id: &str) -> String {
    let encode = |value: &str| -> String {
        url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
    };
    format!(
        "/?panel=chat&session={}&message={}",
        encode(session),
        encode(request_id)
    )
}

pub fn supervisor_chat_deep_link(thread_id: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(thread_id.as_bytes()).collect();
    format!("/?panel=chat&thread={encoded}")
}

/// The push for a supervisor chat reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatReplyPush {
    pub thread_id: String,
    pub title: &'static str,
    pub body: &'static str,
    pub url: String,
    pub turn: Duration,
}

/// Which alert an arbitration is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlertKind {
    Decision,
    Finished,
    Error,
}

impl AlertKind {
    pub fn default_loudness(self) -> AlertLoudness {
        match self {
            AlertKind::Decision => AlertLoudness::TimeSensitive,
            AlertKind::Error => AlertLoudness::Active,
            AlertKind::Finished => AlertLoudness::Passive,
        }
    }
}

/// How hard an alert interrupts, decoupled from its severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AlertLoudness {
    Passive,
    Active,
    TimeSensitive,
}

impl AlertLoudness {
    pub fn interruption_level(self) -> &'static str {
        match self {
            AlertLoudness::Passive => "passive",
            AlertLoudness::Active => "active",
            AlertLoudness::TimeSensitive => "time-sensitive",
        }
    }
}

/// What one recipient subscription reports about itself at arbitration time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecipientPresence {
    pub muted: bool,
    pub foreground: bool,
    pub screen_captured: bool,
    pub privacy_silence: bool,
    pub loudness: Option<AlertLoudness>,
}

/// Why an alert surfaces nowhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuppressReason {
    Muted,
    AlreadyDispatched,
    ScreenCaptured,
    PrivacySilence,
    DesktopFocused,
}

/// The one surface an alert episode takes on one subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertSurface {
    Suppress { reason: SuppressReason },
    ForegroundChip,
    BackgroundPush { loudness: AlertLoudness },
}

/// Picks the single surface for one alert on one subscription.
pub fn arbitrate_alert_surface(
    presence: &RecipientPresence,
    desktop_focused: bool,
    kind: AlertKind,
    already_dispatched: bool,
) -> AlertSurface {
    let reason = if presence.muted {
        Some(SuppressReason::Muted)
    } else if already_dispatched {
        Some(SuppressReason::AlreadyDispatched)
    } else if presence.screen_captured {
        Some(SuppressReason::ScreenCaptured)
    } else if presence.privacy_silence {
        Some(SuppressReason::PrivacySilence)
    } else if kind == AlertKind::Finished && desktop_focused {
        Some(SuppressReason::DesktopFocused)
    } else {
        None
    };
    if let Some(reason) = reason {
        return AlertSurface::Suppress { reason };
    }
    if presence.foreground {
        return AlertSurface::ForegroundChip;
    }
    AlertSurface::BackgroundPush {
        loudness: presence.loudness.unwrap_or(kind.default_loudness()),
    }
}

/// A session's attention edge that may alert: a finished-unread turn or an error demand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionEdge {
    pub session_ref: String,
    pub episode_id: String,
    pub kind: AlertKind,
    pub turn_duration_ms: Option<u64>,
}

/// Reads a `panel.session` frame for an alerting attention edge.
pub fn classify_attention_edge(frame: &Value) -> Option<AttentionEdge> {
    if frame.get("type").and_then(Value::as_str) != Some("panel.session") {
        return None;
    }
    let session = frame.get("session")?;
    let session_ref = session
        .get("sessionRef")
        .and_then(Value::as_str)
        .filter(|raw| SessionRef::parse(raw).is_ok())?;
    if frame
        .get("sessionRef")
        .and_then(Value::as_str)
        .is_some_and(|outer| outer != session_ref)
    {
        return None;
    }
    let axes =
        serde_json::from_value::<AttentionAxes>(session.get("attention")?.get("axes")?.clone())
            .ok()?;
    let episode_id = session
        .get("episodeId")
        .and_then(Value::as_str)
        .filter(|episode| !episode.is_empty())?
        .to_owned();
    let errored = axes.demand == AttentionDemand::Error
        || session.get("outcome").and_then(Value::as_str) == Some("error");
    let kind = if axes.read != AttentionRead::Unread {
        return None;
    } else if errored {
        AlertKind::Error
    } else if axes.demand == AttentionDemand::None
        && axes.completion == AttentionCompletion::Reported
    {
        AlertKind::Finished
    } else {
        return None;
    };
    Some(AttentionEdge {
        session_ref: session_ref.to_owned(),
        episode_id,
        kind,
        turn_duration_ms: session.get("turnDurationMs").and_then(Value::as_u64),
    })
}

/// A finished or error alert held by a subscription's batch window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldAlert {
    pub episode_id: String,
    pub session_ref: String,
    pub kind: AlertKind,
    pub turn_duration_ms: Option<u64>,
}

/// What one owner panel frame means for push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelFrame {
    Ignore,
    Resolved {
        session_ref: String,
    },
    Decision {
        session_ref: String,
        prompt_id: String,
    },
    LeftNeedsYou {
        session_ref: String,
    },
}

/// Reads a frame from the owner panel channel.
pub fn classify_frame(frame: &Value) -> PanelFrame {
    if frame.get("type").and_then(Value::as_str) == Some("panel.sessionRemoved") {
        return frame
            .get("sessionRef")
            .and_then(Value::as_str)
            .filter(|raw| SessionRef::parse(raw).is_ok())
            .map(|raw| PanelFrame::LeftNeedsYou {
                session_ref: raw.to_owned(),
            })
            .unwrap_or(PanelFrame::Ignore);
    }
    if frame.get("type").and_then(Value::as_str) == Some("panel.session") {
        return classify_session_frame(frame);
    }
    if frame.get("type").and_then(Value::as_str) != Some("panel.decision") {
        return PanelFrame::Ignore;
    }
    let Some(session_ref) = frame
        .get("sessionRef")
        .and_then(Value::as_str)
        .filter(|raw| SessionRef::parse(raw).is_ok())
    else {
        return PanelFrame::Ignore;
    };
    let Some(decision) = frame.get("decision").filter(|value| !value.is_null()) else {
        return PanelFrame::Resolved {
            session_ref: session_ref.to_string(),
        };
    };
    match serde_json::from_value::<Escalation>(decision.clone()) {
        Ok(escalation) if escalation.session_ref.as_str() == session_ref => PanelFrame::Decision {
            session_ref: session_ref.to_string(),
            prompt_id: escalation.prompt.prompt_id,
        },
        _ => PanelFrame::Ignore,
    }
}

fn classify_session_frame(frame: &Value) -> PanelFrame {
    let Some(session) = frame.get("session") else {
        return PanelFrame::Ignore;
    };
    let Some(session_ref) = session
        .get("sessionRef")
        .and_then(Value::as_str)
        .filter(|raw| SessionRef::parse(raw).is_ok())
    else {
        return PanelFrame::Ignore;
    };
    if frame
        .get("sessionRef")
        .and_then(Value::as_str)
        .is_some_and(|outer| outer != session_ref)
    {
        return PanelFrame::Ignore;
    }
    let group = session
        .get("attention")
        .and_then(|attention| attention.get("group"))
        .and_then(|group| serde_json::from_value::<AttentionGroup>(group.clone()).ok());
    match group {
        Some(group) if group != AttentionGroup::NeedsYou => PanelFrame::LeftNeedsYou {
            session_ref: session_ref.to_string(),
        },
        _ => PanelFrame::Ignore,
    }
}

/// The phone push for a settled goal that was asked from the phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportPush {
    pub title: String,
    pub body: String,
    pub url: &'static str,
}

/// What the window does with a decision that passed every other check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowVerdict {
    Send,
    Held { flush_in: Option<Duration> },
}

/// Why a decision did not push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    Muted,
    NotNew,
    PanelShown,
}

/// The gate's answer for one decision frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Skipped(Skip),
    Send,
    Held { flush_in: Option<Duration> },
}

#[derive(Debug, Default)]
struct GateInner {
    announced: HashMap<String, String>,
    last_sent: Option<Instant>,
    held: Vec<String>,
    surfaces: HashMap<(String, String), AlertSurface>,
    surface_order: VecDeque<(String, String)>,
    alert_last_sent: HashMap<String, Instant>,
    alert_held: HashMap<String, Vec<HeldAlert>>,
}

/// Decides which decision frames are new cards and paces them.
#[derive(Debug, Default)]
pub struct DecisionGate {
    inner: Mutex<GateInner>,
}

impl DecisionGate {
    pub fn admit(
        &self,
        session_ref: &str,
        prompt_id: &str,
        muted: bool,
        panel_shown: bool,
        now: Instant,
    ) -> Admission {
        if muted {
            return Admission::Skipped(Skip::Muted);
        }
        if !self.is_new_card(session_ref, prompt_id) {
            return Admission::Skipped(Skip::NotNew);
        }
        if panel_shown {
            return Admission::Skipped(Skip::PanelShown);
        }
        match self.window(session_ref, now) {
            WindowVerdict::Send => Admission::Send,
            WindowVerdict::Held { flush_in } => Admission::Held { flush_in },
        }
    }

    pub fn is_new_card(&self, session_ref: &str, prompt_id: &str) -> bool {
        let mut inner = locked(&self.inner);
        if inner
            .announced
            .get(session_ref)
            .is_some_and(|last| last == prompt_id)
        {
            return false;
        }
        if !inner.announced.contains_key(session_ref) && inner.announced.len() >= TRACKED_SESSIONS {
            inner.announced.clear();
        }
        inner
            .announced
            .insert(session_ref.to_string(), prompt_id.to_string());
        true
    }

    pub fn resolved(&self, session_ref: &str) {
        locked(&self.inner).announced.remove(session_ref);
    }

    pub fn left_needs_you(&self, session_ref: &str) -> bool {
        let mut inner = locked(&self.inner);
        let before = inner.held.len();
        inner.held.retain(|held| held != session_ref);
        inner.held.len() != before
    }

    pub fn window(&self, session_ref: &str, now: Instant) -> WindowVerdict {
        let mut inner = locked(&self.inner);
        let open = inner
            .last_sent
            .and_then(|sent| DECISION_BATCH_WINDOW.checked_sub(now.saturating_duration_since(sent)))
            .filter(|left| !left.is_zero());
        match open {
            None => {
                inner.last_sent = Some(now);
                WindowVerdict::Send
            }
            Some(left) => {
                if inner.held.iter().any(|held| held == session_ref) {
                    return WindowVerdict::Held { flush_in: None };
                }
                inner.held.push(session_ref.to_string());
                WindowVerdict::Held {
                    flush_in: (inner.held.len() == 1).then_some(left),
                }
            }
        }
    }

    pub fn take_held(&self, now: Instant) -> Vec<String> {
        let mut inner = locked(&self.inner);
        let held = std::mem::take(&mut inner.held);
        if !held.is_empty() {
            inner.last_sent = Some(now);
        }
        held
    }

    pub fn flush(
        &self,
        now: Instant,
        is_muted: impl Fn(&str) -> bool,
        panel_shown: bool,
    ) -> Vec<String> {
        let mut held = self.take_held(now);
        held.retain(|session_ref| !is_muted(session_ref));
        if panel_shown {
            held.clear();
        }
        held
    }

    pub fn claim_alert_surface(
        &self,
        episode_id: &str,
        subscription_id: &str,
        presence: &RecipientPresence,
        desktop_focused: bool,
        kind: AlertKind,
    ) -> AlertSurface {
        let mut inner = locked(&self.inner);
        let key = (episode_id.to_owned(), subscription_id.to_owned());
        let already = inner.surfaces.contains_key(&key);
        let surface = arbitrate_alert_surface(presence, desktop_focused, kind, already);
        if !matches!(surface, AlertSurface::Suppress { .. }) {
            if !already {
                if inner.surfaces.len() >= TRACKED_SURFACES {
                    if let Some(oldest) = inner.surface_order.pop_front() {
                        inner.surfaces.remove(&oldest);
                    }
                }
                inner.surface_order.push_back(key.clone());
            }
            inner.surfaces.insert(key, surface);
        }
        surface
    }

    pub fn alert_surface(&self, episode_id: &str, subscription_id: &str) -> Option<AlertSurface> {
        locked(&self.inner)
            .surfaces
            .get(&(episode_id.to_owned(), subscription_id.to_owned()))
            .copied()
    }

    pub fn alert_window(
        &self,
        subscription_id: &str,
        alert: HeldAlert,
        now: Instant,
    ) -> WindowVerdict {
        let mut inner = locked(&self.inner);
        let open = inner
            .alert_last_sent
            .get(subscription_id)
            .and_then(|sent| {
                DECISION_BATCH_WINDOW.checked_sub(now.saturating_duration_since(*sent))
            })
            .filter(|left| !left.is_zero());
        match open {
            None => {
                if inner.alert_last_sent.len() >= TRACKED_SESSIONS {
                    inner.alert_last_sent.retain(|_, sent| {
                        now.saturating_duration_since(*sent) < DECISION_BATCH_WINDOW
                    });
                }
                inner
                    .alert_last_sent
                    .insert(subscription_id.to_owned(), now);
                WindowVerdict::Send
            }
            Some(left) => {
                let held = inner
                    .alert_held
                    .entry(subscription_id.to_owned())
                    .or_default();
                if held
                    .iter()
                    .any(|existing| existing.episode_id == alert.episode_id)
                {
                    return WindowVerdict::Held { flush_in: None };
                }
                held.push(alert);
                WindowVerdict::Held {
                    flush_in: (held.len() == 1).then_some(left),
                }
            }
        }
    }

    pub fn take_held_alerts(&self, subscription_id: &str, now: Instant) -> Vec<HeldAlert> {
        let mut inner = locked(&self.inner);
        let held = inner.alert_held.remove(subscription_id).unwrap_or_default();
        if !held.is_empty() {
            inner
                .alert_last_sent
                .insert(subscription_id.to_owned(), now);
        }
        held
    }
}

/// Capture and privacy state a client reports with its panel presence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresenceFlags {
    pub screen_captured: bool,
    pub privacy_silence: bool,
}

/// Which clients currently show the panel. Any one of them keeps pushes back.
#[derive(Debug, Default)]
pub struct PanelPresence {
    viewers: Mutex<HashMap<String, Instant>>,
    flags: Mutex<HashMap<String, PresenceFlags>>,
}

impl PanelPresence {
    pub fn report(&self, viewer: &str, visible: bool, now: Instant) {
        let mut viewers = locked(&self.viewers);
        viewers.retain(|_, at| now.saturating_duration_since(*at) < PANEL_PRESENCE_STALE);
        if visible {
            viewers.insert(viewer.to_string(), now);
        } else {
            viewers.remove(viewer);
        }
    }

    /// Whether any viewer that `counts` shows the panel.
    pub fn shown(&self, now: Instant, counts: impl Fn(&str) -> bool) -> bool {
        locked(&self.viewers).iter().any(|(viewer, at)| {
            now.saturating_duration_since(*at) < PANEL_PRESENCE_STALE && counts(viewer)
        })
    }

    pub fn viewer_shown(&self, viewer: &str, now: Instant) -> bool {
        locked(&self.viewers)
            .get(viewer)
            .is_some_and(|at| now.saturating_duration_since(*at) < PANEL_PRESENCE_STALE)
    }

    pub fn report_flags(&self, viewer: &str, flags: PresenceFlags) {
        let mut all = locked(&self.flags);
        if flags == PresenceFlags::default() {
            all.remove(viewer);
        } else {
            all.insert(viewer.to_string(), flags);
        }
    }

    pub fn flags(&self, viewer: &str) -> PresenceFlags {
        locked(&self.flags).get(viewer).copied().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_removed_cancels_a_held_push_without_admitting_a_push() {
        let gate = DecisionGate::default();
        let now = Instant::now();
        assert_eq!(
            gate.admit("mac:first", "p1", false, false, now),
            Admission::Send
        );
        assert!(matches!(
            gate.admit("mac:removed", "p2", false, false, now),
            Admission::Held { .. }
        ));
        let frame =
            serde_json::json!({ "type": "panel.sessionRemoved", "sessionRef": "mac:removed" });
        match classify_frame(&frame) {
            PanelFrame::LeftNeedsYou { session_ref } => assert!(gate.left_needs_you(&session_ref)),
            other => panic!("removal must only cancel: {other:?}"),
        }
        assert!(!gate.left_needs_you("mac:removed"));
        assert_eq!(
            classify_frame(&serde_json::json!({ "type": "panel.sessionRemoved" })),
            PanelFrame::Ignore
        );
    }

    #[test]
    fn errored_session_with_read_axes_yields_no_attention_edge() {
        let error_demand_read = serde_json::json!({
            "type": "panel.session",
            "sessionRef": "mac:s1",
            "session": {
                "sessionRef": "mac:s1",
                "episodeId": "err:1",
                "attention": {
                    "axes": {
                        "demand": "error",
                        "activity": "stopped",
                        "completion": "none",
                        "read": "read",
                        "ownership": "owner"
                    },
                    "group": "seen"
                }
            }
        });
        assert_eq!(classify_attention_edge(&error_demand_read), None);

        let error_outcome_read = serde_json::json!({
            "type": "panel.session",
            "sessionRef": "mac:s1",
            "session": {
                "sessionRef": "mac:s1",
                "episodeId": "err:2",
                "outcome": "error",
                "attention": {
                    "axes": {
                        "demand": "none",
                        "activity": "stopped",
                        "completion": "reported",
                        "read": "read",
                        "ownership": "owner"
                    },
                    "group": "seen"
                }
            }
        });
        assert_eq!(classify_attention_edge(&error_outcome_read), None);

        let error_unread = serde_json::json!({
            "type": "panel.session",
            "sessionRef": "mac:s1",
            "session": {
                "sessionRef": "mac:s1",
                "episodeId": "err:3",
                "outcome": "error",
                "attention": {
                    "axes": {
                        "demand": "error",
                        "activity": "stopped",
                        "completion": "none",
                        "read": "unread",
                        "ownership": "owner"
                    },
                    "group": "needsYou"
                }
            }
        });
        assert_eq!(
            classify_attention_edge(&error_unread),
            Some(AttentionEdge {
                session_ref: "mac:s1".to_owned(),
                episode_id: "err:3".to_owned(),
                kind: AlertKind::Error,
                turn_duration_ms: None,
            })
        );
    }

    #[test]
    fn classify_attention_edge_reads_turn_duration_ms_from_fleet_session() {
        use crate::fleet::{merge_sessions, InventoryEntry};

        let labels = HashMap::from([("mac".to_owned(), "This Mac".to_owned())]);
        let entries = [InventoryEntry {
            host_id: "mac".to_owned(),
            sessions: vec![serde_json::json!({
                "sessionId": "s1",
                "title": "Done",
                "cwd": "/work/ferryx",
                "agent": "claude",
                "state": "idle",
                "stateSource": "provider",
                "episodeId": "done:42",
                "outcome": "done",
                "turnDurationMs": 75_000,
                "attention": {
                    "axes": {
                        "demand": "none",
                        "activity": "stopped",
                        "completion": "reported",
                        "read": "unread",
                        "ownership": "owner"
                    },
                    "group": "unread"
                }
            })],
            error: None,
            stale: false,
        }];
        let session = merge_sessions(&labels, &entries, 1_000).remove(0);
        let frame = serde_json::json!({
            "type": "panel.session",
            "sessionRef": session.session_ref.as_str(),
            "session": session,
        });
        assert_eq!(
            classify_attention_edge(&frame),
            Some(AttentionEdge {
                session_ref: "mac:s1".to_owned(),
                episode_id: "done:42".to_owned(),
                kind: AlertKind::Finished,
                turn_duration_ms: Some(75_000),
            })
        );
    }
}
