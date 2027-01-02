//! Thin [`RemoteGatewayState`] adapter over [`ferryx_remote_push::push_actor`].

use std::sync::Arc;
use std::time::Instant;

use crate::remote::push::PushService;
use crate::remote::state::{device_sees_session, RemoteGatewayState};
use ferryx_hub_proto::supervisor::push_policy::ReportPush;
use ferryx_hub_proto::supervisor::push_policy::{AttentionEdge, ChatReplyPush};
#[cfg(any(test, feature = "test-support"))]
use ferryx_notify::arbitrator::MobileDeliveryDecision;
use ferryx_notify::arbitrator::{CaptureGuard, DesktopPresenceSummary, MobileDevicePresence};
use ferryx_remote_core::auth::DeviceInfo;

pub use ferryx_remote_push::push_actor::{is_local_host_id, session_matches, PushGatewayView};

#[async_trait::async_trait]
impl PushGatewayView for RemoteGatewayState {
    fn push_service(&self) -> &Arc<PushService> {
        &self.push
    }

    fn live_device(&self, device_id: &str) -> Option<DeviceInfo> {
        self.auth_manager.live_device(device_id)
    }

    async fn device_sees_session(
        self: Arc<Self>,
        device: &DeviceInfo,
        session_ref: &str,
    ) -> bool {
        device_sees_session(device, self.ref_is_machine_owned(session_ref))
            && self.session_ref_granted(device, session_ref).await
    }

    fn grant_scoped(&self, device: &DeviceInfo) -> bool {
        RemoteGatewayState::grant_scoped(self, device)
    }

    fn mobile_device_presence(&self, device_id: &str, now: Instant) -> MobileDevicePresence {
        let flags = self.panel_presence.flags(device_id);
        MobileDevicePresence {
            device_id: device_id.to_string(),
            foreground: self.panel_presence.viewer_shown(device_id, now),
            capture_guard: CaptureGuard {
                screen_captured: flags.screen_captured,
                privacy_silence: flags.privacy_silence,
            },
            last_report_ms: 0,
        }
    }

    fn desktop_presence_summary(&self, now: Instant) -> DesktopPresenceSummary {
        RemoteGatewayState::desktop_presence_summary(self, now)
    }

    async fn push_labels(&self, backend_session_id: &str) -> (String, Option<String>) {
        RemoteGatewayState::push_labels(self, backend_session_id).await
    }

    async fn attention_labels(&self, refs: &[String]) -> (String, Option<String>) {
        RemoteGatewayState::attention_labels(self, refs).await
    }

    fn current_foreground_visit_seq(&self) -> u64 {
        RemoteGatewayState::current_foreground_visit_seq(self)
    }

    fn device_visited_foreground_since(&self, device_id: &str, since_seq: u64) -> bool {
        RemoteGatewayState::device_visited_foreground_since(self, device_id, since_seq)
    }

    fn cancel_held_decision_matching(&self, session_ref_or_id: &str) {
        RemoteGatewayState::cancel_held_decision_matching(self, session_ref_or_id)
    }
}

/// Single serialized push dispatcher owned by [`RemoteGatewayState`].
#[derive(Debug)]
pub struct PushActor(ferryx_remote_push::push_actor::PushActor);

impl PushActor {
    pub fn new(initial_muted: impl IntoIterator<Item = String>) -> Self {
        Self(ferryx_remote_push::push_actor::PushActor::new(
            initial_muted,
        ))
    }

    pub async fn set_session_muted(&self, session_ref: &str, muted: bool) {
        self.0.set_session_muted(session_ref, muted).await
    }

    pub async fn send_test_push(
        &self,
        state: &Arc<RemoteGatewayState>,
        sub: ferryx_remote_push::apns::ApnsSubscription,
        notification: ferryx_remote_push::push::AgentStateNotification,
    ) -> ferryx_remote_push::push::SendOutcome {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0.send_test_push(&view, sub, notification).await
    }

    pub async fn enqueue_decision(
        &self,
        state: &Arc<RemoteGatewayState>,
        session_refs: &[String],
        episode_id: String,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0
            .enqueue_decision(&view, session_refs, episode_id, now)
            .await
    }

    pub async fn dispatch_decision(
        &self,
        state: &Arc<RemoteGatewayState>,
        session_refs: &[String],
        episode_id: String,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0
            .dispatch_decision(&view, session_refs, episode_id, now)
            .await
    }

    pub async fn enqueue_attention(
        &self,
        state: &Arc<RemoteGatewayState>,
        edge: AttentionEdge,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0.enqueue_attention(&view, edge, now).await
    }

    pub async fn dispatch_attention(
        &self,
        state: &Arc<RemoteGatewayState>,
        edge: AttentionEdge,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0.dispatch_attention(&view, edge, now).await
    }

    pub async fn enqueue_flush_alert_batch(
        &self,
        state: &Arc<RemoteGatewayState>,
        key: &str,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0.enqueue_flush_alert_batch(&view, key, now).await
    }

    pub async fn flush_alert_batch(
        &self,
        state: &Arc<RemoteGatewayState>,
        key: &str,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0.flush_alert_batch(&view, key, now).await
    }

    pub async fn enqueue_goal_report(
        &self,
        state: &Arc<RemoteGatewayState>,
        goal_id: &str,
        state_label: &str,
        report: &ReportPush,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0
            .enqueue_goal_report(&view, goal_id, state_label, report, now)
            .await
    }

    pub async fn dispatch_goal_report(
        &self,
        state: &Arc<RemoteGatewayState>,
        goal_id: &str,
        state_label: &str,
        report: &ReportPush,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0
            .dispatch_goal_report(&view, goal_id, state_label, report, now)
            .await
    }

    pub async fn dispatch_chat_reply(
        &self,
        state: &Arc<RemoteGatewayState>,
        push: &ChatReplyPush,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0.dispatch_chat_reply(&view, push, now).await
    }

    pub async fn dispatch_vault_approval(
        &self,
        state: &Arc<RemoteGatewayState>,
        subject: String,
        body: String,
        now: Instant,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0
            .dispatch_vault_approval(&view, subject, body, now)
            .await
    }

    pub async fn acknowledge_session(
        &self,
        state: &Arc<RemoteGatewayState>,
        session_ref_or_id: &str,
        clear_all_kinds: bool,
    ) -> usize {
        let view: Arc<dyn PushGatewayView> = Arc::clone(state) as Arc<dyn PushGatewayView>;
        self.0
            .acknowledge_session(&view, session_ref_or_id, clear_all_kinds)
            .await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn flush_outbound_for_test(&self) {
        self.0.flush_outbound_for_test().await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn last_decision(
        &self,
        episode_id: &str,
        device_id: &str,
    ) -> Option<MobileDeliveryDecision> {
        self.0.last_decision(episode_id, device_id).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn tracked_structural_key_counts(&self) -> (usize, usize) {
        self.0.tracked_structural_key_counts().await
    }
}
