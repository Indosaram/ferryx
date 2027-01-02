//! Unified serialized mobile push dispatcher (`WP-4`).
//!
//! All 4 mobile push paths (`Decision`, `Attention(Finished/Error)`, `GoalReport`, `ChatReply`)
//! as well as session/episode `kind: "clear"` withdrawals flow through [`PushActor`], so
//! [`ferryx_notify::arbitrate_mobile_delivery`], [`ferryx_notify::CaptureGuard`],
//! [`ferryx_notify::MuteStore`], [`ferryx_notify::AlertLoudness`], and at-most-once episode
//! claims apply identically across every path.

use crate::push::{
    attention_notification, decision_notification, AgentStateNotification, AlertLoudness,
    FinishedMode, PreparedPush, PushKind, PushService, PushStore, PushSubscription, SendOutcome,
};
use ferryx_hub_proto::supervisor::panel_contract::SessionRef;
use ferryx_hub_proto::supervisor::push_policy::{
    AttentionEdge, ChatReplyPush, HeldAlert, ReportPush, WindowVerdict, DECISION_BATCH_WINDOW,
};
use ferryx_notify::arbitrator::{
    arbitrate_mobile_delivery, select_clear_withdrawals, BoundedLru, CaptureGuard,
    DesktopPresenceSummary, MobileDeliveryDecision, MobileDevicePresence, MobilePushPrefs,
    PushKind as NotifyPushKind, SuppressReason,
};
use ferryx_notify::mute::MuteStore;
use ferryx_notify::{
    AlertLoudness as NotifyLoudness, FinishedMode as NotifyFinishedMode,
    LoudnessOverrides as NotifyLoudnessOverrides,
};
use ferryx_remote_core::auth::DeviceInfo;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};

const CLAIM_CACHE_CAPACITY: usize = 4096;
const DELIVERED_STRUCTURAL_KEY_CAPACITY: usize = 4096;
const TRACKED_ALERT_SESSIONS: usize = 1024;

/// Gateway seam consumed by [`PushActor`] so the push dispatcher stays decoupled from the
/// desktop/daemon gateway state.
#[async_trait::async_trait]
pub trait PushGatewayView: Send + Sync {
    fn push_service(&self) -> &Arc<PushService>;
    fn live_device(&self, device_id: &str) -> Option<DeviceInfo>;
    /// Whether a push about `session_ref` may reach `device`: its scope and its grant, as they
    /// stand now.
    async fn device_sees_session(self: Arc<Self>, device: &DeviceInfo, session_ref: &str) -> bool;
    /// Whether the device is limited to its grant, so host-wide notices must not reach it.
    fn grant_scoped(&self, device: &DeviceInfo) -> bool;
    fn mobile_device_presence(&self, device_id: &str, now: Instant) -> MobileDevicePresence;
    fn desktop_presence_summary(&self, now: Instant) -> DesktopPresenceSummary;
    async fn push_labels(&self, backend_session_id: &str) -> (String, Option<String>);
    async fn attention_labels(&self, refs: &[String]) -> (String, Option<String>);
    fn current_foreground_visit_seq(&self) -> u64;
    fn device_visited_foreground_since(&self, device_id: &str, since_seq: u64) -> bool;
    fn cancel_held_decision_matching(&self, session_ref_or_id: &str);
}

fn to_notify_loudness(loudness: AlertLoudness) -> NotifyLoudness {
    match loudness {
        AlertLoudness::Passive => NotifyLoudness::Passive,
        AlertLoudness::Active => NotifyLoudness::Active,
        AlertLoudness::TimeSensitive => NotifyLoudness::TimeSensitive,
    }
}

fn from_notify_loudness(loudness: NotifyLoudness) -> AlertLoudness {
    match loudness {
        NotifyLoudness::Passive => AlertLoudness::Passive,
        NotifyLoudness::Active => AlertLoudness::Active,
        NotifyLoudness::TimeSensitive => AlertLoudness::TimeSensitive,
    }
}

fn to_notify_prefs(sub: &PushSubscription) -> MobilePushPrefs {
    MobilePushPrefs {
        needs_input: sub.needs_input,
        finished_mode: match sub.finished_mode {
            FinishedMode::Off => NotifyFinishedMode::Off,
            FinishedMode::LongTurns => NotifyFinishedMode::LongTurns,
            FinishedMode::EveryTurn => NotifyFinishedMode::EveryTurn,
        },
        error_enabled: sub.error_enabled,
        loudness: NotifyLoudnessOverrides {
            decision: sub.loudness.decision.map(to_notify_loudness),
            finished: sub.loudness.finished.map(to_notify_loudness),
            error: sub.loudness.error.map(to_notify_loudness),
        },
    }
}

pub fn is_local_host_id(host_id: &str) -> bool {
    host_id == "local" || host_id == ferryx_foundation::constants::reference_host_id()
}

pub fn session_matches(candidate: &str, ack_target: &str) -> bool {
    if candidate == ack_target {
        return true;
    }
    match (SessionRef::parse(candidate), SessionRef::parse(ack_target)) {
        // Two qualified SessionRefs match only if they name the exact same host+session
        // (handled above) or both alias this local host with the same backend session id.
        (Ok(cand), Ok(ack)) => {
            cand.backend_session_id() == ack.backend_session_id()
                && is_local_host_id(cand.host_id())
                && is_local_host_id(ack.host_id())
        }
        // Bare local ack_target falls back to local-host candidates only, never remote hosts.
        (Ok(cand), Err(_)) => {
            is_local_host_id(cand.host_id()) && cand.backend_session_id() == ack_target
        }
        // Bare local candidate matches a qualified local-host ack_target only.
        (Err(_), Ok(ack)) => {
            is_local_host_id(ack.host_id()) && ack.backend_session_id() == candidate
        }
        (Err(_), Err(_)) => false,
    }
}

enum OutboundPushJob {
    Send {
        state: Arc<dyn PushGatewayView>,
        prepared: PreparedPush,
        log_context: &'static str,
        done: Option<oneshot::Sender<SendOutcome>>,
    },
    #[cfg(any(test, feature = "test-support"))]
    Barrier(oneshot::Sender<()>),
}

struct DispatchAck {
    enqueued: usize,
    completions: Vec<oneshot::Receiver<SendOutcome>>,
}

enum PushCommand {
    DispatchDecision {
        state: Weak<dyn PushGatewayView>,
        session_refs: Vec<String>,
        episode_id: String,
        now: Instant,
        track_completion: bool,
        reply: oneshot::Sender<DispatchAck>,
    },
    DispatchAttention {
        state: Weak<dyn PushGatewayView>,
        edge: AttentionEdge,
        now: Instant,
        track_completion: bool,
        reply: oneshot::Sender<DispatchAck>,
    },
    FlushAlertBatch {
        state: Weak<dyn PushGatewayView>,
        key: String,
        now: Instant,
        track_completion: bool,
        reply: oneshot::Sender<DispatchAck>,
    },
    DispatchGoalReport {
        state: Weak<dyn PushGatewayView>,
        goal_id: String,
        goal_state_label: String,
        report: ReportPush,
        now: Instant,
        track_completion: bool,
        reply: oneshot::Sender<DispatchAck>,
    },
    DispatchChatReply {
        state: Weak<dyn PushGatewayView>,
        push: ChatReplyPush,
        now: Instant,
        track_completion: bool,
        reply: oneshot::Sender<DispatchAck>,
    },
    DispatchVaultApproval {
        state: Weak<dyn PushGatewayView>,
        subject: String,
        body: String,
        now: Instant,
        reply: oneshot::Sender<DispatchAck>,
    },
    AcknowledgeSession {
        state: Weak<dyn PushGatewayView>,
        session_ref_or_id: String,
        clear_all_kinds: bool,
        reply: oneshot::Sender<usize>,
    },
    SetSessionMuted {
        session_ref: String,
        muted: bool,
        reply: oneshot::Sender<()>,
    },
    SendTestPush {
        state: Weak<dyn PushGatewayView>,
        sub: PushSubscription,
        notification: AgentStateNotification,
        reply: oneshot::Sender<Result<oneshot::Receiver<SendOutcome>, SendOutcome>>,
    },
    #[cfg(any(test, feature = "test-support"))]
    FlushOutbound {
        reply: oneshot::Sender<Vec<oneshot::Receiver<()>>>,
    },
    #[cfg(any(test, feature = "test-support"))]
    LastDecision {
        episode_id: String,
        device_id: String,
        reply: oneshot::Sender<Option<MobileDeliveryDecision>>,
    },
    #[cfg(any(test, feature = "test-support"))]
    TrackedStructuralKeyCounts {
        reply: oneshot::Sender<(usize, usize)>,
    },
}

#[derive(Debug, Clone)]
struct HeldBatchAlert {
    alert: HeldAlert,
    held_seq: u64,
}

struct PushActorInner {
    claims: BoundedLru<(String, String), NotifyLoudness>,
    last_decisions: BoundedLru<(String, String), MobileDeliveryDecision>,
    mute_store: MuteStore,
    delivered_by_structural_key: BTreeMap<String, Vec<String>>,
    delivered_structural_key_order: VecDeque<String>,
    structural_keys_by_session: HashMap<String, BTreeSet<String>>,
    /// Sessions each device's notification for a structural key stands for: key -> device -> sessions.
    members_by_structural_key: HashMap<String, BTreeMap<String, BTreeSet<String>>>,
    alert_last_sent: HashMap<String, Instant>,
    alert_held: HashMap<String, Vec<HeldBatchAlert>>,
    outbound_queues: HashMap<String, mpsc::UnboundedSender<OutboundPushJob>>,
    chat_dispatch_seq: u64,
    goal_dispatch_seq: u64,
}

impl PushActorInner {
    fn new(initial_muted: Vec<String>) -> Self {
        let mut mute_store = MuteStore::new();
        for session_ref in initial_muted {
            mute_store.set_muted(&session_ref, true);
        }
        Self {
            claims: BoundedLru::new(CLAIM_CACHE_CAPACITY),
            last_decisions: BoundedLru::new(CLAIM_CACHE_CAPACITY),
            mute_store,
            delivered_by_structural_key: BTreeMap::new(),
            delivered_structural_key_order: VecDeque::new(),
            structural_keys_by_session: HashMap::new(),
            members_by_structural_key: HashMap::new(),
            alert_last_sent: HashMap::new(),
            alert_held: HashMap::new(),
            outbound_queues: HashMap::new(),
            chat_dispatch_seq: 0,
            goal_dispatch_seq: 0,
        }
    }

    fn enqueue_outbound(
        &mut self,
        state: &Arc<dyn PushGatewayView>,
        device_id: &str,
        job: OutboundPushJob,
    ) {
        let job = if let Some(tx) = self.outbound_queues.get(device_id) {
            match tx.send(job) {
                Ok(()) => return,
                Err(mpsc::error::SendError(returned)) => {
                    self.outbound_queues.remove(device_id);
                    returned
                }
            }
        } else {
            job
        };
        if self.outbound_queues.len() >= 64 {
            self.outbound_queues
                .retain(|id, tx| !tx.is_closed() && state.live_device(id).is_some());
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<OutboundPushJob>();
        let _ = tx.send(job);
        self.outbound_queues.insert(device_id.to_string(), tx);
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                match job {
                    OutboundPushJob::Send {
                        state,
                        prepared,
                        log_context,
                        done,
                    } => {
                        let outcome = state.push_service().dispatch_prepared_push(&prepared).await;
                        if let SendOutcome::Failed(ref error) = outcome {
                            tracing::warn!("{log_context} failed: {error}");
                        }
                        if let Some(done) = done {
                            let _ = done.send(outcome);
                        }
                    }
                    #[cfg(any(test, feature = "test-support"))]
                    OutboundPushJob::Barrier(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    fn enqueue_outbound_barriers(&mut self) -> Vec<oneshot::Receiver<()>> {
        let mut barriers = Vec::with_capacity(self.outbound_queues.len());
        self.outbound_queues.retain(|_, tx| {
            let (done_tx, done_rx) = oneshot::channel();
            if tx.send(OutboundPushJob::Barrier(done_tx)).is_ok() {
                barriers.push(done_rx);
                true
            } else {
                false
            }
        });
        barriers
    }

    fn is_muted(&self, session_ref: &str, store: &PushStore) -> bool {
        self.mute_store.is_muted(session_ref) || store.is_session_muted(session_ref)
    }

    fn record_delivered(&mut self, session_keys: &[String], structural_key: &str, device_id: &str) {
        if self
            .delivered_by_structural_key
            .contains_key(structural_key)
        {
            if let Some(pos) = self
                .delivered_structural_key_order
                .iter()
                .position(|k| k == structural_key)
            {
                self.delivered_structural_key_order.remove(pos);
            }
            self.delivered_structural_key_order
                .push_back(structural_key.to_string());
        } else {
            while self.delivered_by_structural_key.len() >= DELIVERED_STRUCTURAL_KEY_CAPACITY {
                let Some(evicted) = self.delivered_structural_key_order.pop_front() else {
                    break;
                };
                if self.delivered_by_structural_key.remove(&evicted).is_some() {
                    self.members_by_structural_key.remove(&evicted);
                    self.structural_keys_by_session.retain(|_, set| {
                        set.remove(&evicted);
                        !set.is_empty()
                    });
                }
            }
            self.delivered_structural_key_order
                .push_back(structural_key.to_string());
        }
        let devices = self
            .delivered_by_structural_key
            .entry(structural_key.to_string())
            .or_default();
        if !devices.iter().any(|id| id == device_id) {
            devices.push(device_id.to_string());
        }
        let members = self
            .members_by_structural_key
            .entry(structural_key.to_string())
            .or_default()
            .entry(device_id.to_string())
            .or_default();
        for session_key in session_keys {
            members.insert(session_key.clone());
            self.structural_keys_by_session
                .entry(session_key.clone())
                .or_default()
                .insert(structural_key.to_string());
        }
    }

    fn alert_window(
        &mut self,
        subscription_id: &str,
        alert: HeldAlert,
        held_seq: u64,
        now: Instant,
    ) -> WindowVerdict {
        let open = self
            .alert_last_sent
            .get(subscription_id)
            .and_then(|sent| {
                DECISION_BATCH_WINDOW.checked_sub(now.saturating_duration_since(*sent))
            })
            .filter(|left| !left.is_zero());
        match open {
            None => {
                if self.alert_last_sent.len() >= TRACKED_ALERT_SESSIONS {
                    self.alert_last_sent.retain(|_, sent| {
                        now.saturating_duration_since(*sent) < DECISION_BATCH_WINDOW
                    });
                }
                self.alert_last_sent.insert(subscription_id.to_owned(), now);
                WindowVerdict::Send
            }
            Some(left) => {
                let held = self
                    .alert_held
                    .entry(subscription_id.to_owned())
                    .or_default();
                if held
                    .iter()
                    .any(|existing| existing.alert.episode_id == alert.episode_id)
                {
                    return WindowVerdict::Held { flush_in: None };
                }
                held.push(HeldBatchAlert { alert, held_seq });
                WindowVerdict::Held {
                    flush_in: (held.len() == 1).then_some(left),
                }
            }
        }
    }

    fn take_held_alerts(&mut self, subscription_id: &str, now: Instant) -> Vec<HeldBatchAlert> {
        let held = self.alert_held.remove(subscription_id).unwrap_or_default();
        if !held.is_empty() {
            self.alert_last_sent.insert(subscription_id.to_owned(), now);
        }
        held
    }

    fn cancel_held_alerts_for_session(&mut self, session_ref_or_id: &str) {
        self.alert_held.retain(|_, entries| {
            entries.retain(|entry| !session_matches(&entry.alert.session_ref, session_ref_or_id));
            !entries.is_empty()
        });
    }

    fn take_clear_targets(
        &mut self,
        session_ref_or_id: &str,
        clear_all_kinds: bool,
    ) -> Vec<(String, Vec<String>)> {
        let mut candidate_skeys = BTreeSet::new();
        let keys_to_inspect: Vec<String> = self
            .structural_keys_by_session
            .keys()
            .filter(|k| session_matches(k, session_ref_or_id))
            .cloned()
            .collect();
        for k in &keys_to_inspect {
            if clear_all_kinds {
                if let Some(skeys) = self.structural_keys_by_session.remove(k) {
                    candidate_skeys.extend(skeys);
                }
            } else if let Some(skeys) = self.structural_keys_by_session.get_mut(k) {
                let decision_keys: Vec<String> = skeys
                    .iter()
                    .filter(|skey| skey.starts_with("decision:"))
                    .cloned()
                    .collect();
                for skey in decision_keys {
                    skeys.remove(&skey);
                    candidate_skeys.insert(skey);
                }
                if skeys.is_empty() {
                    self.structural_keys_by_session.remove(k);
                }
            }
        }
        let mut out = Vec::new();
        for skey in candidate_skeys {
            let mut cleared_devices = Vec::new();
            let mut others_remain = false;
            if let Some(devices) = self.members_by_structural_key.get_mut(&skey) {
                devices.retain(|device_id, members| {
                    members.retain(|member| !session_matches(member, session_ref_or_id));
                    if members.is_empty() {
                        cleared_devices.push(device_id.clone());
                    }
                    !members.is_empty()
                });
                others_remain = !devices.is_empty();
            }
            if others_remain {
                if let Some(delivered) = self.delivered_by_structural_key.get_mut(&skey) {
                    delivered.retain(|device_id| !cleared_devices.contains(device_id));
                }
            } else {
                self.members_by_structural_key.remove(&skey);
                self.structural_keys_by_session.retain(|_, set| {
                    set.remove(&skey);
                    !set.is_empty()
                });
                cleared_devices =
                    select_clear_withdrawals(&mut self.delivered_by_structural_key, &skey);
                self.delivered_structural_key_order.retain(|k| k != &skey);
            }
            if !cleared_devices.is_empty() {
                out.push((skey, cleared_devices));
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn arbitrate_for_device(
        &mut self,
        state: &dyn PushGatewayView,
        kind: NotifyPushKind,
        episode_id: &str,
        muted: bool,
        sub: &PushSubscription,
        desktop_presence: DesktopPresenceSummary,
        turn_duration_ms: Option<u64>,
        now: Instant,
    ) -> MobileDeliveryDecision {
        self.arbitrate_for_device_with_claim(
            state,
            kind,
            episode_id,
            muted,
            sub,
            desktop_presence,
            turn_duration_ms,
            now,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn arbitrate_for_device_with_claim(
        &mut self,
        state: &dyn PushGatewayView,
        kind: NotifyPushKind,
        episode_id: &str,
        muted: bool,
        sub: &PushSubscription,
        desktop_presence: DesktopPresenceSummary,
        turn_duration_ms: Option<u64>,
        now: Instant,
        claim_on_emit: bool,
    ) -> MobileDeliveryDecision {
        let claim_key = (episode_id.to_string(), sub.device_id.clone());
        let already_claimed = self.claims.contains(&claim_key);
        let device = state.mobile_device_presence(&sub.device_id, now);
        let prefs = to_notify_prefs(sub);
        let decision = arbitrate_mobile_delivery(
            kind,
            muted,
            already_claimed,
            CaptureGuard::default(),
            &device,
            desktop_presence,
            &prefs,
            turn_duration_ms,
        );
        self.last_decisions.insert(claim_key.clone(), decision);
        match decision {
            MobileDeliveryDecision::EmitMobilePush { loudness } => {
                if claim_on_emit {
                    self.claims.insert(claim_key, loudness);
                }
            }
            MobileDeliveryDecision::Suppress {
                reason: SuppressReason::DeviceForeground,
            } => {
                // Foreground UI renders the live snapshot; claim the episode so a later
                // transition to background never replays the already-seen alert as a push.
                self.claims.insert(claim_key, prefs.resolve_loudness(kind));
            }
            MobileDeliveryDecision::Suppress { .. } => {}
        }
        decision
    }
}

struct ActorBootstrap {
    rx: mpsc::UnboundedReceiver<PushCommand>,
    initial_muted: Vec<String>,
}

/// Single serialized push dispatcher driven against a [`PushGatewayView`].
pub struct PushActor {
    tx: mpsc::UnboundedSender<PushCommand>,
    bootstrap: Mutex<Option<ActorBootstrap>>,
}

impl std::fmt::Debug for PushActor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushActor").finish_non_exhaustive()
    }
}

impl PushActor {
    pub fn new(initial_muted: impl IntoIterator<Item = String>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            bootstrap: Mutex::new(Some(ActorBootstrap {
                rx,
                initial_muted: initial_muted.into_iter().collect(),
            })),
        }
    }

    fn ensure_started(&self) {
        let Some(boot) = self.bootstrap.lock().take() else {
            return;
        };
        let weak_tx = self.tx.downgrade();
        tokio::spawn(run_actor(boot.rx, boot.initial_muted, weak_tx));
    }

    pub async fn set_session_muted(&self, session_ref: &str, muted: bool) {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::SetSessionMuted {
                session_ref: session_ref.to_string(),
                muted,
                reply,
            })
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    async fn finish_dispatch(rx: oneshot::Receiver<DispatchAck>) -> usize {
        let Ok(ack) = rx.await else {
            return 0;
        };
        for done in ack.completions {
            let _ = done.await;
        }
        ack.enqueued
    }

    pub async fn enqueue_decision(
        &self,
        state: &Arc<dyn PushGatewayView>,
        session_refs: &[String],
        episode_id: String,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::DispatchDecision {
                state: Arc::downgrade(state),
                session_refs: session_refs.to_vec(),
                episode_id,
                now,
                track_completion: false,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    pub async fn dispatch_decision(
        &self,
        state: &Arc<dyn PushGatewayView>,
        session_refs: &[String],
        episode_id: String,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::DispatchDecision {
                state: Arc::downgrade(state),
                session_refs: session_refs.to_vec(),
                episode_id,
                now,
                track_completion: true,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    pub async fn enqueue_attention(
        &self,
        state: &Arc<dyn PushGatewayView>,
        edge: AttentionEdge,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::DispatchAttention {
                state: Arc::downgrade(state),
                edge,
                now,
                track_completion: false,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    pub async fn dispatch_attention(
        &self,
        state: &Arc<dyn PushGatewayView>,
        edge: AttentionEdge,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::DispatchAttention {
                state: Arc::downgrade(state),
                edge,
                now,
                track_completion: true,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    pub async fn enqueue_flush_alert_batch(
        &self,
        state: &Arc<dyn PushGatewayView>,
        key: &str,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::FlushAlertBatch {
                state: Arc::downgrade(state),
                key: key.to_string(),
                now,
                track_completion: false,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    pub async fn flush_alert_batch(
        &self,
        state: &Arc<dyn PushGatewayView>,
        key: &str,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::FlushAlertBatch {
                state: Arc::downgrade(state),
                key: key.to_string(),
                now,
                track_completion: true,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    pub async fn enqueue_goal_report(
        &self,
        state: &Arc<dyn PushGatewayView>,
        goal_id: &str,
        goal_state_label: &str,
        report: &ReportPush,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::DispatchGoalReport {
                state: Arc::downgrade(state),
                goal_id: goal_id.to_string(),
                goal_state_label: goal_state_label.to_string(),
                report: report.clone(),
                now,
                track_completion: false,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    pub async fn dispatch_goal_report(
        &self,
        state: &Arc<dyn PushGatewayView>,
        goal_id: &str,
        goal_state_label: &str,
        report: &ReportPush,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::DispatchGoalReport {
                state: Arc::downgrade(state),
                goal_id: goal_id.to_string(),
                goal_state_label: goal_state_label.to_string(),
                report: report.clone(),
                now,
                track_completion: true,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    pub async fn dispatch_chat_reply(
        &self,
        state: &Arc<dyn PushGatewayView>,
        push: &ChatReplyPush,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::DispatchChatReply {
                state: Arc::downgrade(state),
                push: push.clone(),
                now,
                track_completion: true,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    /// Tells the phones that the vault waits for an answer. `acknowledge_session(subject)`
    /// withdraws it once someone answered.
    pub async fn dispatch_vault_approval(
        &self,
        state: &Arc<dyn PushGatewayView>,
        subject: String,
        body: String,
        now: Instant,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::DispatchVaultApproval {
                state: Arc::downgrade(state),
                subject,
                body,
                now,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        Self::finish_dispatch(rx).await
    }

    pub async fn acknowledge_session(
        &self,
        state: &Arc<dyn PushGatewayView>,
        session_ref_or_id: &str,
        clear_all_kinds: bool,
    ) -> usize {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::AcknowledgeSession {
                state: Arc::downgrade(state),
                session_ref_or_id: session_ref_or_id.to_string(),
                clear_all_kinds,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        rx.await.unwrap_or(0)
    }

    /// Routes an explicit test push through the serialized actor and per-device FIFO outbound
    /// queue so `seal_seq` allocation and push delivery stay strictly ordered with alerts/clears.
    pub async fn send_test_push(
        &self,
        state: &Arc<dyn PushGatewayView>,
        sub: PushSubscription,
        notification: AgentStateNotification,
    ) -> SendOutcome {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::SendTestPush {
                state: Arc::downgrade(state),
                sub,
                notification,
                reply,
            })
            .is_err()
        {
            return SendOutcome::Failed("push actor unavailable".into());
        }
        match rx.await {
            Ok(Ok(done_rx)) => done_rx
                .await
                .unwrap_or_else(|_| SendOutcome::Failed("test push delivery aborted".into())),
            Ok(Err(outcome)) => outcome,
            Err(_) => SendOutcome::Failed("push actor dropped test push".into()),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn flush_outbound_for_test(&self) {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self.tx.send(PushCommand::FlushOutbound { reply }).is_err() {
            return;
        }
        if let Ok(barriers) = rx.await {
            for done in barriers {
                let _ = done.await;
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn last_decision(
        &self,
        episode_id: &str,
        device_id: &str,
    ) -> Option<MobileDeliveryDecision> {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::LastDecision {
                episode_id: episode_id.to_string(),
                device_id: device_id.to_string(),
                reply,
            })
            .is_err()
        {
            return None;
        }
        rx.await.ok().flatten()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn tracked_structural_key_counts(&self) -> (usize, usize) {
        self.ensure_started();
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(PushCommand::TrackedStructuralKeyCounts { reply })
            .is_err()
        {
            return (0, 0);
        }
        rx.await.unwrap_or((0, 0))
    }
}

async fn run_actor(
    mut rx: mpsc::UnboundedReceiver<PushCommand>,
    initial_muted: Vec<String>,
    weak_tx: mpsc::WeakUnboundedSender<PushCommand>,
) {
    let mut inner = PushActorInner::new(initial_muted);
    while let Some(cmd) = rx.recv().await {
        match cmd {
            PushCommand::SetSessionMuted {
                session_ref,
                muted,
                reply,
            } => {
                inner.mute_store.set_muted(&session_ref, muted);
                let _ = reply.send(());
            }
            PushCommand::SendTestPush {
                state,
                sub,
                notification,
                reply,
            } => {
                let result = match state.upgrade() {
                    Some(state) => {
                        handle_send_test_push(&mut inner, &state, sub, &notification).await
                    }
                    None => Err(SendOutcome::Failed("gateway unavailable".into())),
                };
                let _ = reply.send(result);
            }
            PushCommand::DispatchDecision {
                state,
                session_refs,
                episode_id,
                now,
                track_completion,
                reply,
            } => {
                let ack = match state.upgrade() {
                    Some(state) => {
                        handle_dispatch_decision(
                            &mut inner,
                            &state,
                            &session_refs,
                            &episode_id,
                            now,
                            track_completion,
                        )
                        .await
                    }
                    None => DispatchAck {
                        enqueued: 0,
                        completions: Vec::new(),
                    },
                };
                let _ = reply.send(ack);
            }
            PushCommand::DispatchAttention {
                state,
                edge,
                now,
                track_completion,
                reply,
            } => {
                let ack = match state.upgrade() {
                    Some(state) => {
                        handle_dispatch_attention(
                            &mut inner,
                            &state,
                            &edge,
                            now,
                            track_completion,
                            &weak_tx,
                        )
                        .await
                    }
                    None => DispatchAck {
                        enqueued: 0,
                        completions: Vec::new(),
                    },
                };
                let _ = reply.send(ack);
            }
            PushCommand::FlushAlertBatch {
                state,
                key,
                now,
                track_completion,
                reply,
            } => {
                let ack = match state.upgrade() {
                    Some(state) => {
                        handle_flush_alert_batch(&mut inner, &state, &key, now, track_completion)
                            .await
                    }
                    None => DispatchAck {
                        enqueued: 0,
                        completions: Vec::new(),
                    },
                };
                let _ = reply.send(ack);
            }
            PushCommand::DispatchGoalReport {
                state,
                goal_id,
                goal_state_label,
                report,
                now,
                track_completion,
                reply,
            } => {
                let ack = match state.upgrade() {
                    Some(state) => {
                        handle_dispatch_goal_report(
                            &mut inner,
                            &state,
                            &goal_id,
                            &goal_state_label,
                            &report,
                            now,
                            track_completion,
                        )
                        .await
                    }
                    None => DispatchAck {
                        enqueued: 0,
                        completions: Vec::new(),
                    },
                };
                let _ = reply.send(ack);
            }
            PushCommand::DispatchChatReply {
                state,
                push,
                now,
                track_completion,
                reply,
            } => {
                let ack = match state.upgrade() {
                    Some(state) => {
                        handle_dispatch_chat_reply(&mut inner, &state, &push, now, track_completion)
                            .await
                    }
                    None => DispatchAck {
                        enqueued: 0,
                        completions: Vec::new(),
                    },
                };
                let _ = reply.send(ack);
            }
            PushCommand::DispatchVaultApproval {
                state,
                subject,
                body,
                now,
                reply,
            } => {
                let ack = match state.upgrade() {
                    Some(state) => {
                        let notice = SubjectNotice {
                            kind: NotifyPushKind::Decision,
                            episode_id: subject.clone(),
                            skey: ferryx_remote_core::push_seal::structural_key(
                                "decision", &subject, "vault",
                            ),
                            turn_ms: None,
                            log_context: "vault approval push",
                            notification: AgentStateNotification {
                                agent_id: subject,
                                agent_name: "Ferryx".to_string(),
                                worktree: None,
                                state: PushKind::Decision.state().to_string(),
                                title: "Vault approval needed".to_string(),
                                body,
                                url: Some(
                                    ferryx_hub_proto::supervisor::push_policy::PANEL_DEEP_LINK
                                        .to_string(),
                                ),
                            },
                        };
                        dispatch_subject_notice(&mut inner, &state, &notice, now, true).await
                    }
                    None => DispatchAck {
                        enqueued: 0,
                        completions: Vec::new(),
                    },
                };
                let _ = reply.send(ack);
            }
            PushCommand::AcknowledgeSession {
                state,
                session_ref_or_id,
                clear_all_kinds,
                reply,
            } => {
                let sent = match state.upgrade() {
                    Some(state) => {
                        handle_acknowledge_session(
                            &mut inner,
                            &state,
                            &session_ref_or_id,
                            clear_all_kinds,
                        )
                        .await
                    }
                    None => 0,
                };
                let _ = reply.send(sent);
            }
            #[cfg(any(test, feature = "test-support"))]
            PushCommand::FlushOutbound { reply } => {
                let _ = reply.send(inner.enqueue_outbound_barriers());
            }
            #[cfg(any(test, feature = "test-support"))]
            PushCommand::LastDecision {
                episode_id,
                device_id,
                reply,
            } => {
                let decision = inner.last_decisions.get(&(episode_id, device_id)).copied();
                let _ = reply.send(decision);
            }
            #[cfg(any(test, feature = "test-support"))]
            PushCommand::TrackedStructuralKeyCounts { reply } => {
                let _ = reply.send((
                    inner.delivered_by_structural_key.len(),
                    inner.structural_keys_by_session.len(),
                ));
            }
        }
    }
}

async fn handle_dispatch_decision(
    inner: &mut PushActorInner,
    state: &Arc<dyn PushGatewayView>,
    session_refs: &[String],
    episode_id: &str,
    now: Instant,
    track_completion: bool,
) -> DispatchAck {
    let apns_sender = state.push_service().apns().await;
    if apns_sender.is_none() && state.push_service().relay().is_none() {
        return DispatchAck {
            enqueued: 0,
            completions: Vec::new(),
        };
    }
    let desktop_presence = state.desktop_presence_summary(now);

    let mut targets = Vec::new();
    for sub in state.push_service().store.list_subscriptions() {
        let Some(device) = state.live_device(&sub.device_id) else {
            continue;
        };
        let mut refs = Vec::new();
        for session_ref in session_refs {
            if Arc::clone(state)
                .device_sees_session(&device, session_ref)
                .await
            {
                refs.push(session_ref.clone());
            }
        }
        if refs.is_empty() {
            continue;
        }
        let muted = refs
            .iter()
            .all(|session_ref| inner.is_muted(session_ref, &state.push_service().store));
        match inner.arbitrate_for_device(
            state.as_ref(),
            NotifyPushKind::Decision,
            episode_id,
            muted,
            &sub,
            desktop_presence,
            None,
            now,
        ) {
            MobileDeliveryDecision::EmitMobilePush { loudness } => {
                targets.push((sub, refs, from_notify_loudness(loudness)));
            }
            MobileDeliveryDecision::Suppress { reason } => {
                tracing::debug!(device_id = %sub.device_id, ?reason, "decision push suppressed");
            }
        }
    }

    let mut enqueued = 0;
    let mut completions = Vec::new();
    for (sub, refs, loudness) in targets {
        let (agent, worktree) = match refs.as_slice() {
            [only] => {
                let backend = SessionRef::parse(only)
                    .map(|parsed| parsed.backend_session_id().to_string())
                    .unwrap_or_else(|_| only.clone());
                state.push_labels(&backend).await
            }
            _ => (String::new(), None),
        };
        let notification = decision_notification(&refs, &agent, worktree.as_deref());
        let skey = match refs.as_slice() {
            [only] => ferryx_remote_core::push_seal::structural_key("decision", only, "decision"),
            _ => ferryx_remote_core::push_seal::structural_key("decision", "", "decision"),
        };
        match state
            .push_service()
            .prepare_push_payload(apns_sender.as_ref(), &sub, &notification, loudness, &skey)
            .await
        {
            Ok(prepared) => {
                inner.record_delivered(&refs, &skey, &sub.device_id);
                let done = if track_completion {
                    let (done_tx, done_rx) = oneshot::channel();
                    completions.push(done_rx);
                    Some(done_tx)
                } else {
                    None
                };
                let device_id = sub.device_id.clone();
                inner.enqueue_outbound(
                    state,
                    &device_id,
                    OutboundPushJob::Send {
                        state: Arc::clone(state),
                        prepared,
                        log_context: "phone push",
                        done,
                    },
                );
                enqueued += 1;
            }
            Err(error) => {
                tracing::warn!("phone push failed: {error}");
            }
        }
    }
    DispatchAck {
        enqueued,
        completions,
    }
}

async fn handle_dispatch_attention(
    inner: &mut PushActorInner,
    state: &Arc<dyn PushGatewayView>,
    edge: &AttentionEdge,
    now: Instant,
    track_completion: bool,
    weak_tx: &mpsc::WeakUnboundedSender<PushCommand>,
) -> DispatchAck {
    let apns_sender = state.push_service().apns().await;
    if apns_sender.is_none() && state.push_service().relay().is_none() {
        return DispatchAck {
            enqueued: 0,
            completions: Vec::new(),
        };
    }
    let push_kind = PushKind::from_alert_kind(edge.kind);
    let notify_kind = match push_kind {
        PushKind::Decision => NotifyPushKind::Decision,
        PushKind::Finished => NotifyPushKind::Finished,
        PushKind::Error => NotifyPushKind::Error,
    };
    let muted = inner.is_muted(&edge.session_ref, &state.push_service().store);
    let desktop_presence = state.desktop_presence_summary(now);

    let held_template = || HeldAlert {
        episode_id: edge.episode_id.clone(),
        session_ref: edge.session_ref.clone(),
        kind: edge.kind,
        turn_duration_ms: edge.turn_duration_ms,
    };

    let mut apns_now = Vec::new();
    let mut flushes = Vec::new();

    for sub in state.push_service().store.list_subscriptions() {
        let Some(device) = state.live_device(&sub.device_id) else {
            continue;
        };
        if !Arc::clone(state)
            .device_sees_session(&device, &edge.session_ref)
            .await
        {
            continue;
        }
        match inner.arbitrate_for_device_with_claim(
            state.as_ref(),
            notify_kind,
            &edge.episode_id,
            muted,
            &sub,
            desktop_presence,
            edge.turn_duration_ms,
            now,
            false,
        ) {
            MobileDeliveryDecision::EmitMobilePush { loudness } => {
                let key = sub.alert_key();
                let held_seq = state.current_foreground_visit_seq();
                match inner.alert_window(&key, held_template(), held_seq, now) {
                    WindowVerdict::Send => {
                        inner
                            .claims
                            .insert((edge.episode_id.clone(), sub.device_id.clone()), loudness);
                        apns_now.push((sub, from_notify_loudness(loudness)));
                    }
                    WindowVerdict::Held { flush_in } => {
                        if let Some(wait) = flush_in {
                            flushes.push((key, wait));
                        }
                    }
                }
            }
            MobileDeliveryDecision::Suppress { reason } => {
                tracing::debug!(
                    device_id = %sub.device_id,
                    kind = push_kind.state(),
                    ?reason,
                    "attention alert suppressed"
                );
            }
        }
    }

    for (key, wait) in flushes {
        let state = Arc::downgrade(state);
        let weak_tx = weak_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            if let (Some(tx), Some(state)) = (weak_tx.upgrade(), state.upgrade()) {
                let (reply, rx) = oneshot::channel();
                if tx
                    .send(PushCommand::FlushAlertBatch {
                        state: Arc::downgrade(&state),
                        key,
                        now: Instant::now(),
                        track_completion: false,
                        reply,
                    })
                    .is_ok()
                {
                    let _ = PushActor::finish_dispatch(rx).await;
                }
            }
        });
    }

    let refs = [edge.session_ref.clone()];
    let mut enqueued = 0;
    let mut completions = Vec::new();
    for (sub, loudness) in apns_now {
        let (agent, worktree) = state.attention_labels(&refs).await;
        let notification = attention_notification(push_kind, &refs, &agent, worktree.as_deref());
        let skey = ferryx_remote_core::push_seal::structural_key(
            push_kind.state(),
            &edge.session_ref,
            push_kind.state(),
        );
        match state
            .push_service()
            .prepare_push_payload(apns_sender.as_ref(), &sub, &notification, loudness, &skey)
            .await
        {
            Ok(prepared) => {
                inner.record_delivered(&refs, &skey, &sub.device_id);
                let done = if track_completion {
                    let (done_tx, done_rx) = oneshot::channel();
                    completions.push(done_rx);
                    Some(done_tx)
                } else {
                    None
                };
                let device_id = sub.device_id.clone();
                inner.enqueue_outbound(
                    state,
                    &device_id,
                    OutboundPushJob::Send {
                        state: Arc::clone(state),
                        prepared,
                        log_context: "attention push",
                        done,
                    },
                );
                enqueued += 1;
            }
            Err(error) => {
                tracing::warn!("attention push failed: {error}");
            }
        }
    }
    DispatchAck {
        enqueued,
        completions,
    }
}

async fn handle_flush_alert_batch(
    inner: &mut PushActorInner,
    state: &Arc<dyn PushGatewayView>,
    key: &str,
    now: Instant,
    track_completion: bool,
) -> DispatchAck {
    let empty = || DispatchAck {
        enqueued: 0,
        completions: Vec::new(),
    };
    let mut held = inner.take_held_alerts(key, now);
    if held.is_empty() {
        return empty();
    }
    let Some(sub) = state
        .push_service()
        .store
        .list_subscriptions()
        .into_iter()
        .find(|sub| sub.alert_key() == key)
    else {
        return empty();
    };
    let Some(paired) = state.live_device(&sub.device_id) else {
        return empty();
    };
    // The owner may have scoped the device since these alerts were held.
    if state.grant_scoped(&paired) {
        let mut granted = Vec::new();
        for entry in held {
            if Arc::clone(state)
                .device_sees_session(&paired, &entry.alert.session_ref)
                .await
            {
                granted.push(entry);
            }
        }
        held = granted;
    }
    let device = state.mobile_device_presence(&sub.device_id, now);
    let desktop_presence = state.desktop_presence_summary(now);
    let prefs = to_notify_prefs(&sub);

    let apns_sender = state.push_service().apns().await;
    if apns_sender.is_none() && state.push_service().relay().is_none() {
        return empty();
    }

    let mut enqueued = 0;
    let mut completions = Vec::new();
    for kind in [PushKind::Error, PushKind::Finished] {
        let notify_kind = match kind {
            PushKind::Error => NotifyPushKind::Error,
            PushKind::Finished => NotifyPushKind::Finished,
            PushKind::Decision => NotifyPushKind::Decision,
        };
        let mut chosen_loudness = None;
        let refs: Vec<String> = held
            .iter()
            .filter(|entry| {
                let alert = &entry.alert;
                if PushKind::from_alert_kind(alert.kind) != kind {
                    return false;
                }
                let claim_key = (alert.episode_id.clone(), sub.device_id.clone());
                let already_claimed = inner.claims.contains(&claim_key);
                let visited_foreground =
                    state.device_visited_foreground_since(&sub.device_id, entry.held_seq);
                let mut effective_device = device.clone();
                if visited_foreground {
                    effective_device.foreground = true;
                }
                let muted = inner.is_muted(&alert.session_ref, &state.push_service().store);
                let decision = arbitrate_mobile_delivery(
                    notify_kind,
                    muted,
                    already_claimed,
                    CaptureGuard::default(),
                    &effective_device,
                    desktop_presence,
                    &prefs,
                    alert.turn_duration_ms,
                );
                inner.last_decisions.insert(claim_key.clone(), decision);
                match decision {
                    MobileDeliveryDecision::EmitMobilePush { loudness } => {
                        inner.claims.insert(claim_key, loudness);
                        chosen_loudness.get_or_insert(from_notify_loudness(loudness));
                        true
                    }
                    MobileDeliveryDecision::Suppress {
                        reason: SuppressReason::DeviceForeground,
                    } => {
                        inner
                            .claims
                            .insert(claim_key, prefs.resolve_loudness(notify_kind));
                        false
                    }
                    MobileDeliveryDecision::Suppress { .. } => false,
                }
            })
            .map(|entry| entry.alert.session_ref.clone())
            .collect();
        if refs.is_empty() {
            continue;
        }
        let loudness = chosen_loudness.unwrap_or_else(|| kind.default_loudness());
        let (agent, worktree) = state.attention_labels(&refs).await;
        let notification = attention_notification(kind, &refs, &agent, worktree.as_deref());
        let skey = match refs.as_slice() {
            [only] => {
                ferryx_remote_core::push_seal::structural_key(kind.state(), only, kind.state())
            }
            _ => ferryx_remote_core::push_seal::structural_key(kind.state(), "", kind.state()),
        };
        match state
            .push_service()
            .prepare_push_payload(apns_sender.as_ref(), &sub, &notification, loudness, &skey)
            .await
        {
            Ok(prepared) => {
                inner.record_delivered(&refs, &skey, &sub.device_id);
                let done = if track_completion {
                    let (done_tx, done_rx) = oneshot::channel();
                    completions.push(done_rx);
                    Some(done_tx)
                } else {
                    None
                };
                let device_id = sub.device_id.clone();
                inner.enqueue_outbound(
                    state,
                    &device_id,
                    OutboundPushJob::Send {
                        state: Arc::clone(state),
                        prepared,
                        log_context: "attention push",
                        done,
                    },
                );
                enqueued += 1;
            }
            Err(error) => {
                tracing::warn!("attention push failed: {error}");
            }
        }
    }
    DispatchAck {
        enqueued,
        completions,
    }
}

async fn handle_dispatch_goal_report(
    inner: &mut PushActorInner,
    state: &Arc<dyn PushGatewayView>,
    goal_id: &str,
    goal_state_label: &str,
    report: &ReportPush,
    now: Instant,
    track_completion: bool,
) -> DispatchAck {
    let apns_sender = state.push_service().apns().await;
    if apns_sender.is_none() && state.push_service().relay().is_none() {
        return DispatchAck {
            enqueued: 0,
            completions: Vec::new(),
        };
    }
    inner.goal_dispatch_seq = inner.goal_dispatch_seq.saturating_add(1);
    let episode_id = format!(
        "goal:{goal_id}:{goal_state_label}:{}",
        inner.goal_dispatch_seq
    );
    let skey = ferryx_remote_core::push_seal::structural_key("decision", goal_id, "goal");
    let desktop_presence = state.desktop_presence_summary(now);
    let notification = AgentStateNotification {
        agent_id: String::new(),
        agent_name: "Ferryx".to_string(),
        worktree: None,
        state: "decision".to_string(),
        title: report.title.clone(),
        body: report.body.clone(),
        url: Some(report.url.to_string()),
    };

    let goal_key = goal_id.to_string();
    let mut enqueued = 0;
    let mut completions = Vec::new();
    for sub in state.push_service().store.list_subscriptions() {
        let Some(device) = state.live_device(&sub.device_id) else {
            continue;
        };
        // Goal, chat and vault notices speak for the whole host, which no grant covers.
        if device.access_scope != ferryx_remote_core::auth::DeviceAccessScope::Machine
            || state.grant_scoped(&device)
        {
            continue;
        }
        match inner.arbitrate_for_device(
            state.as_ref(),
            NotifyPushKind::GoalReport,
            &episode_id,
            false,
            &sub,
            desktop_presence,
            None,
            now,
        ) {
            MobileDeliveryDecision::EmitMobilePush { loudness } => {
                match state
                    .push_service()
                    .prepare_push_payload(
                        apns_sender.as_ref(),
                        &sub,
                        &notification,
                        from_notify_loudness(loudness),
                        &skey,
                    )
                    .await
                {
                    Ok(prepared) => {
                        inner.record_delivered(
                            std::slice::from_ref(&goal_key),
                            &skey,
                            &sub.device_id,
                        );
                        let done = if track_completion {
                            let (done_tx, done_rx) = oneshot::channel();
                            completions.push(done_rx);
                            Some(done_tx)
                        } else {
                            None
                        };
                        let device_id = sub.device_id.clone();
                        inner.enqueue_outbound(
                            state,
                            &device_id,
                            OutboundPushJob::Send {
                                state: Arc::clone(state),
                                prepared,
                                log_context: "goal report push",
                                done,
                            },
                        );
                        enqueued += 1;
                    }
                    Err(error) => {
                        tracing::warn!("goal report push failed: {error}");
                    }
                }
            }
            MobileDeliveryDecision::Suppress { reason } => {
                tracing::debug!(device_id = %sub.device_id, ?reason, "goal report push suppressed");
            }
        }
    }
    DispatchAck {
        enqueued,
        completions,
    }
}

/// One alert about a single subject, sent to every registered phone that should hear it.
struct SubjectNotice {
    kind: NotifyPushKind,
    episode_id: String,
    skey: String,
    turn_ms: Option<u64>,
    log_context: &'static str,
    /// `agent_id` is the subject a later acknowledge withdraws.
    notification: AgentStateNotification,
}

async fn handle_dispatch_chat_reply(
    inner: &mut PushActorInner,
    state: &Arc<dyn PushGatewayView>,
    push: &ChatReplyPush,
    now: Instant,
    track_completion: bool,
) -> DispatchAck {
    inner.chat_dispatch_seq = inner.chat_dispatch_seq.saturating_add(1);
    let notice = SubjectNotice {
        kind: NotifyPushKind::ChatReply,
        episode_id: format!("chat:{}:{}", push.thread_id, inner.chat_dispatch_seq),
        skey: ferryx_remote_core::push_seal::structural_key("finished", &push.thread_id, "chat"),
        turn_ms: Some(u64::try_from(push.turn.as_millis()).unwrap_or(u64::MAX)),
        log_context: "supervisor chat push",
        notification: AgentStateNotification {
            agent_id: push.thread_id.clone(),
            agent_name: "Ferryx".to_string(),
            worktree: None,
            state: PushKind::Finished.state().to_string(),
            title: push.title.to_string(),
            body: push.body.to_string(),
            url: Some(push.url.clone()),
        },
    };
    dispatch_subject_notice(inner, state, &notice, now, track_completion).await
}

async fn dispatch_subject_notice(
    inner: &mut PushActorInner,
    state: &Arc<dyn PushGatewayView>,
    notice: &SubjectNotice,
    now: Instant,
    track_completion: bool,
) -> DispatchAck {
    let apns_sender = state.push_service().apns().await;
    if apns_sender.is_none() && state.push_service().relay().is_none() {
        return DispatchAck {
            enqueued: 0,
            completions: Vec::new(),
        };
    }
    let desktop_presence = state.desktop_presence_summary(now);
    let mut enqueued = 0;
    let mut completions = Vec::new();
    for sub in state.push_service().store.list_subscriptions() {
        let Some(device) = state.live_device(&sub.device_id) else {
            continue;
        };
        // Goal, chat and vault notices speak for the whole host, which no grant covers.
        if device.access_scope != ferryx_remote_core::auth::DeviceAccessScope::Machine
            || state.grant_scoped(&device)
        {
            continue;
        }
        match inner.arbitrate_for_device(
            state.as_ref(),
            notice.kind,
            &notice.episode_id,
            false,
            &sub,
            desktop_presence,
            notice.turn_ms,
            now,
        ) {
            MobileDeliveryDecision::EmitMobilePush { loudness } => {
                match state
                    .push_service()
                    .prepare_push_payload(
                        apns_sender.as_ref(),
                        &sub,
                        &notice.notification,
                        from_notify_loudness(loudness),
                        &notice.skey,
                    )
                    .await
                {
                    Ok(prepared) => {
                        inner.record_delivered(
                            std::slice::from_ref(&notice.notification.agent_id),
                            &notice.skey,
                            &sub.device_id,
                        );
                        let done = if track_completion {
                            let (done_tx, done_rx) = oneshot::channel();
                            completions.push(done_rx);
                            Some(done_tx)
                        } else {
                            None
                        };
                        let device_id = sub.device_id.clone();
                        inner.enqueue_outbound(
                            state,
                            &device_id,
                            OutboundPushJob::Send {
                                state: Arc::clone(state),
                                prepared,
                                log_context: notice.log_context,
                                done,
                            },
                        );
                        enqueued += 1;
                    }
                    Err(error) => {
                        tracing::warn!("{} failed: {error}", notice.log_context);
                    }
                }
            }
            MobileDeliveryDecision::Suppress { reason } => {
                tracing::debug!(device_id = %sub.device_id, ?reason, "{} suppressed", notice.log_context);
            }
        }
    }
    DispatchAck {
        enqueued,
        completions,
    }
}

async fn handle_send_test_push(
    inner: &mut PushActorInner,
    state: &Arc<dyn PushGatewayView>,
    sub: PushSubscription,
    notification: &AgentStateNotification,
) -> Result<oneshot::Receiver<SendOutcome>, SendOutcome> {
    let apns_sender = state.push_service().apns().await;
    let loudness = notification.loudness(&sub.loudness);
    let skey = ferryx_remote_core::push_seal::structural_key(
        &notification.state,
        &notification.agent_id,
        &notification.state,
    );
    let prepared = state
        .push_service()
        .prepare_push_payload(apns_sender.as_ref(), &sub, notification, loudness, &skey)
        .await
        .map_err(SendOutcome::Failed)?;
    let (done_tx, done_rx) = oneshot::channel();
    let device_id = sub.device_id.clone();
    inner.enqueue_outbound(
        state,
        &device_id,
        OutboundPushJob::Send {
            state: Arc::clone(state),
            prepared,
            log_context: "test push",
            done: Some(done_tx),
        },
    );
    Ok(done_rx)
}

async fn handle_acknowledge_session(
    inner: &mut PushActorInner,
    state: &Arc<dyn PushGatewayView>,
    session_ref_or_id: &str,
    clear_all_kinds: bool,
) -> usize {
    state.cancel_held_decision_matching(session_ref_or_id);
    if clear_all_kinds {
        inner.cancel_held_alerts_for_session(session_ref_or_id);
    }
    let targets = inner.take_clear_targets(session_ref_or_id, clear_all_kinds);
    if targets.is_empty() {
        return 0;
    }
    let apns_sender = state.push_service().apns().await;
    if apns_sender.is_none() && state.push_service().relay().is_none() {
        return 0;
    }
    let mut enqueued = 0;
    for (skey, device_ids) in targets {
        for device_id in device_ids {
            if state.live_device(&device_id).is_none()
                || state
                    .push_service()
                    .store
                    .device_seal_key(&device_id)
                    .is_none()
            {
                continue;
            }
            for sub in state
                .push_service()
                .store
                .subscriptions_for_device(&device_id)
            {
                match state
                    .push_service()
                    .prepare_clear_payload(apns_sender.as_ref(), &sub, &skey)
                    .await
                {
                    Ok(Some(prepared)) => {
                        inner.enqueue_outbound(
                            state,
                            &device_id,
                            OutboundPushJob::Send {
                                state: Arc::clone(state),
                                prepared,
                                log_context: "clear push withdrawal",
                                done: None,
                            },
                        );
                        enqueued += 1;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!("clear push withdrawal failed: {error}");
                    }
                }
            }
        }
    }
    enqueued
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::{
        RelayPushError, RelayPushOutcome, RelayPushPlatform, RelayPushRequest, RelayPushSender,
    };

    struct MockGateway {
        push: Arc<PushService>,
    }

    #[async_trait::async_trait]
    impl PushGatewayView for MockGateway {
        fn push_service(&self) -> &Arc<PushService> {
            &self.push
        }
        fn live_device(&self, _device_id: &str) -> Option<DeviceInfo> {
            None
        }
        async fn device_sees_session(
            self: Arc<Self>,
            _device: &DeviceInfo,
            _session_ref: &str,
        ) -> bool {
            true
        }
        fn grant_scoped(&self, _device: &DeviceInfo) -> bool {
            false
        }
        fn mobile_device_presence(&self, _device_id: &str, _now: Instant) -> MobileDevicePresence {
            MobileDevicePresence::default()
        }
        fn desktop_presence_summary(&self, _now: Instant) -> DesktopPresenceSummary {
            DesktopPresenceSummary::default()
        }
        async fn push_labels(&self, _backend_session_id: &str) -> (String, Option<String>) {
            ("agent".into(), None)
        }
        async fn attention_labels(&self, _refs: &[String]) -> (String, Option<String>) {
            ("agent".into(), None)
        }
        fn current_foreground_visit_seq(&self) -> u64 {
            0
        }
        fn device_visited_foreground_since(&self, _device_id: &str, _since_seq: u64) -> bool {
            false
        }
        fn cancel_held_decision_matching(&self, _session_ref_or_id: &str) {}
    }

    struct MockRelay {
        seen: Mutex<Vec<RelayPushRequest>>,
        responses: Mutex<VecDeque<Result<RelayPushOutcome, RelayPushError>>>,
        first_started: Mutex<Option<oneshot::Sender<()>>>,
        first_release: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
    }

    impl MockRelay {
        fn new(responses: Vec<Result<RelayPushOutcome, RelayPushError>>) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
                first_started: Mutex::new(None),
                first_release: tokio::sync::Mutex::new(None),
            }
        }
    }

    #[async_trait::async_trait]
    impl RelayPushSender for MockRelay {
        async fn send_push(
            &self,
            request: RelayPushRequest,
        ) -> Result<RelayPushOutcome, RelayPushError> {
            self.seen.lock().push(request);
            let started = self.first_started.lock().take();
            if let Some(tx) = started {
                let _ = tx.send(());
                if let Some(rx) = self.first_release.lock().await.take() {
                    let _ = rx.await;
                }
            }
            self.responses
                .lock()
                .pop_front()
                .unwrap_or(Ok(RelayPushOutcome::Delivered))
        }
    }

    fn test_notif(state: &str) -> AgentStateNotification {
        AgentStateNotification {
            agent_id: "s1".into(),
            agent_name: "claude".into(),
            worktree: None,
            state: state.into(),
            title: "Alert".into(),
            body: "Body".into(),
            url: None,
        }
    }

    #[tokio::test]
    async fn unsealable_relay_alerts_never_leave_and_dead_tokens_are_removed_only_on_gone() {
        let push = Arc::new(PushService::new(None));
        push.install_no_apns_for_test();
        let relay = Arc::new(MockRelay::new(vec![
            Err(RelayPushError::Unsupported),
            Ok(RelayPushOutcome::Gone),
        ]));
        push.set_relay_push(Some(relay.clone()));
        push.store
            .subscribe_fcm("dev-1", "fcm-tok-1", true)
            .unwrap();
        let state: Arc<dyn PushGatewayView> = Arc::new(MockGateway {
            push: Arc::clone(&push),
        });
        let actor = PushActor::new(std::iter::empty());
        let sub = push.store.subscriptions_for_device("dev-1").remove(0);

        // No seal key => refused locally, nothing sent to relay, token kept.
        let outcome = actor
            .send_test_push(&state, sub.clone(), test_notif("test"))
            .await;
        assert!(matches!(outcome, SendOutcome::Failed(_)));
        assert!(relay.seen.lock().is_empty());
        assert_eq!(push.store.fcm_for_device("dev-1").len(), 1);

        // Add seal key: typed relay error keeps token; Gone removes it.
        let key_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, [7u8; 32]);
        push.store
            .set_device_seal_key("dev-1", Some(key_b64))
            .unwrap();

        let outcome = actor
            .send_test_push(&state, sub.clone(), test_notif("test"))
            .await;
        assert!(matches!(outcome, SendOutcome::Failed(_)));
        assert_eq!(push.store.fcm_for_device("dev-1").len(), 1);

        let outcome = actor.send_test_push(&state, sub, test_notif("test")).await;
        assert_eq!(outcome, SendOutcome::Gone);
        assert!(push.store.fcm_for_device("dev-1").is_empty());
        assert_eq!(relay.seen.lock().len(), 2);
        assert_eq!(relay.seen.lock()[0].platform, RelayPushPlatform::Fcm);
    }

    #[tokio::test]
    async fn per_device_fifo_order_holds_across_concurrent_relay_sends() {
        let push = Arc::new(PushService::new(None));
        push.install_no_apns_for_test();
        let relay = Arc::new(MockRelay::new(vec![
            Ok(RelayPushOutcome::Delivered),
            Ok(RelayPushOutcome::Delivered),
        ]));
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *relay.first_started.lock() = Some(started_tx);
        *relay.first_release.lock().await = Some(release_rx);
        push.set_relay_push(Some(relay.clone()));

        let key_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, [9u8; 32]);
        push.store
            .subscribe_fcm_with_options("dev-order", "fcm-ord", true, None, Some(Some(key_b64)))
            .unwrap();
        let state: Arc<dyn PushGatewayView> = Arc::new(MockGateway {
            push: Arc::clone(&push),
        });
        let actor = Arc::new(PushActor::new(std::iter::empty()));
        let sub = push.store.subscriptions_for_device("dev-order").remove(0);

        let first = tokio::spawn({
            let actor = Arc::clone(&actor);
            let state = Arc::clone(&state);
            let sub = sub.clone();
            async move {
                actor
                    .send_test_push(&state, sub, test_notif("decision"))
                    .await
            }
        });
        started_rx.await.unwrap();
        let second = tokio::spawn({
            let actor = Arc::clone(&actor);
            let state = Arc::clone(&state);
            async move {
                actor
                    .send_test_push(&state, sub, test_notif("finished"))
                    .await
            }
        });
        // While first is blocked in flight, second must not have reached the relay yet.
        assert_eq!(relay.seen.lock().len(), 1);
        release_tx.send(()).unwrap();
        assert_eq!(first.await.unwrap(), SendOutcome::Delivered);
        assert_eq!(second.await.unwrap(), SendOutcome::Delivered);

        let seen = relay.seen.lock();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].envelope["seq"], 1);
        assert_eq!(seen[1].envelope["seq"], 2);
    }
}
