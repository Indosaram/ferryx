use crate::arbitrator::{select_clear_withdrawals, BoundedLru, MobileDeliveryDecision, PushKind};
use crate::diagnostics::{DiagnosticEvent, NotificationDiagnostics};
use crate::model::{
    AlertLoudness, AttentionCounts, AttentionItem, AttentionKey, AttentionKind, AttentionShelf,
    AttentionSnapshot, AttentionStatus, ChattyPrompt, InitialTriage, NavigationTarget,
    NotificationSettings, PromptAction, SystemNoticeKind,
};
use crate::mute::MuteStore;
use crate::presence::DesktopPresenceMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Settle delay before an unobserved `Completed` turn raises an OS banner and enters `Active`.
pub const DONE_SETTLE_MS: u64 = 2_000;
/// Window within which a Bell and an Agent completion coalesce into a single alert.
pub const BELL_COALESCE_WINDOW_MS: u64 = 1_500;
/// Minimum interval between consecutive accepted TerminalBell alerts for the same session.
pub const BELL_THROTTLE_MS: u64 = 1_000;
/// Keepalive interval for re-syncing active desktop presence / privacy_silence to the daemon
/// (well inside the daemon's 120s `DESKTOP_FOCUS_STALE` TTL).
pub const PRESENCE_KEEPALIVE_MS: u64 = 45_000;
/// Capacity of the `(episode_id, device_id)` surface claim LRU.
pub const SURFACE_CLAIM_CAPACITY: usize = 4_096;
/// Capacity of the `(key_stable_id, episode_id)` alert counter LRU.
pub const EPISODE_ALERT_CAPACITY: usize = 4_096;
/// Maximum number of retained ephemeral `System::Mcp` / `System::TestProbe` items.
pub const MAX_EPHEMERAL_SYSTEM_ITEMS: usize = 64;

/// What raised a `Bell` item other than a BEL, and so which setting governs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BellSource {
    /// OSC 9/777, governed by `osc_notifications`.
    Osc,
    /// A long command that ended, governed by `notify_on_finish`.
    CommandFinish,
}

/// Rendered banner payload emitted to the OS adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BannerContent {
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<NavigationTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_action: Option<PromptAction>,
}

/// User or system actions dispatched into [`AttentionKernel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AttentionAction {
    #[serde(rename_all = "camelCase")]
    Acknowledge {
        key: AttentionKey,
    },
    AcknowledgeAll,
    #[serde(rename_all = "camelCase")]
    Snooze {
        key: AttentionKey,
        until_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    Settle {
        key: AttentionKey,
    },
    #[serde(rename_all = "camelCase")]
    MuteSession {
        session_ref: String,
        muted: bool,
    },
    #[serde(rename_all = "camelCase")]
    RespondPromptAction {
        session_ref: String,
        episode_id: String,
        choice: String,
    },
}

/// Inputs accepted by [`AttentionKernel::apply`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AttentionInput {
    #[serde(rename_all = "camelCase")]
    SessionState {
        key: AttentionKey,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        episode_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<AttentionKind>,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<NavigationTarget>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_action: Option<PromptAction>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_duration_ms: Option<u64>,
        #[serde(default)]
        suppressed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initial_triage: Option<InitialTriage>,
    },
    #[serde(rename_all = "camelCase")]
    TerminalBell {
        key: AttentionKey,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<NavigationTarget>,
    },
    #[serde(rename_all = "camelCase")]
    OscNotification {
        key: AttentionKey,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<NavigationTarget>,
    },
    /// A long shell command ended, as reported by the shell's OSC 133 marks.
    #[serde(rename_all = "camelCase")]
    CommandFinished {
        key: AttentionKey,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<NavigationTarget>,
    },
    #[serde(rename_all = "camelCase")]
    LocalSubmit {
        key: AttentionKey,
        kind: AttentionKind,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        episode_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<NavigationTarget>,
    },
    /// The session's process ended without the user closing it. Nothing the session reports
    /// afterwards replaces this: a session id never runs again.
    #[serde(rename_all = "camelCase")]
    SessionExited {
        key: AttentionKey,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<NavigationTarget>,
    },
    #[serde(rename_all = "camelCase")]
    RemoveItem {
        key: AttentionKey,
    },
    /// The session an item was filed under turned out to be another one: `to` holds it from here
    /// on, unless that session already has a newer item. `seen_at_ms` is when `to` was last on
    /// screen in front of the user.
    #[serde(rename_all = "camelCase")]
    MoveItem {
        from: AttentionKey,
        to: AttentionKey,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen_at_ms: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    WindowFocus {
        window_label: String,
        focused: bool,
    },
    #[serde(rename_all = "camelCase")]
    WindowClosed {
        window_label: String,
    },
    #[serde(rename_all = "camelCase")]
    Observe {
        window_label: String,
        activity_mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_session_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interacted_at_ms: Option<u64>,
    },
    Action(AttentionAction),
    UpdateSettings(NotificationSettings),
    Tick,
}

/// Pure side-effect intents emitted by [`AttentionKernel::apply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum KernelEffect {
    PublishSnapshot(AttentionSnapshot),
    #[serde(rename_all = "camelCase")]
    ShowDesktopBanner {
        key: AttentionKey,
        content: BannerContent,
        present_in_foreground: bool,
        sound: bool,
    },
    #[serde(rename_all = "camelCase")]
    WithdrawDesktopBanner {
        key: AttentionKey,
    },
    #[serde(rename_all = "camelCase")]
    PlayCustomSound {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        volume_percent: u8,
        force: bool,
    },
    #[serde(rename_all = "camelCase")]
    SetBadgeAndTray {
        count: u32,
    },
    #[serde(rename_all = "camelCase")]
    ScheduleTimer {
        wake_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    EmitMobileClear {
        device_id: String,
        structural_key: String,
        loudness: AlertLoudness,
    },
    #[serde(rename_all = "camelCase")]
    SyncDesktopPresenceToDaemon {
        any_focused: bool,
        active_recently: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_session: Option<String>,
        #[serde(default)]
        privacy_silence: bool,
    },
    #[serde(rename_all = "camelCase")]
    ForwardAckToDaemon {
        key: AttentionKey,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        episode_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ForwardPromptResponseToDaemon {
        session_ref: String,
        episode_id: String,
        choice: String,
    },
}

/// Deterministic trace event emitted for `specs/AttentionLifecycleTrace.tla`.
///
/// Carries only raw inputs and observed kernel outputs/snapshots; `AttentionLifecycleTrace.tla`
/// steps the formal model state from these events and checks all 6 invariants directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KernelTraceEvent {
    pub step: usize,
    pub event: String,
    pub now_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_kind: Option<PushKind>,
    pub bell_enabled: bool,
    pub include_mail: bool,
    pub observed: bool,
    pub focused: bool,
    pub screen_captured: bool,
    pub privacy_silence: bool,
    pub emitted_banners: usize,
    pub withdrawn_banners: usize,
    pub emitted_sound: bool,
    pub active_count: usize,
    pub badge_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_status: Option<String>,
    pub session_banner_shown: bool,
    pub push_emitted: bool,
}

/// Pure single-authority attention state machine.
#[derive(Debug, Clone)]
pub struct AttentionKernel {
    pub items: BTreeMap<AttentionKey, AttentionItem>,
    pub presence: DesktopPresenceMap,
    pub settings: NotificationSettings,
    pub mutes: MuteStore,
    pub surface_claims: BoundedLru<(String, String), MobileDeliveryDecision>,
    pub diagnostics: NotificationDiagnostics,
    pub revision: u64,
    /// What raised a session's `Bell` item when it was not a BEL.
    bell_sources: BTreeMap<AttentionKey, BellSource>,
    last_bell_ms: BTreeMap<AttentionKey, u64>,
    last_agent_completed_ms: BTreeMap<AttentionKey, u64>,
    last_chatty_prompt: Option<ChattyPrompt>,
    last_synced_presence: Option<(bool, bool, Option<String>, bool)>,
    last_presence_sync_ms: Option<u64>,
    last_published_badge: Option<u32>,
    last_scheduled_wake: Option<u64>,
    delivered_mobile_push_keys: BTreeMap<String, Vec<String>>,
    /// Bounded LRU tracking episode alert counts per `(key_id, episode_id)`.
    episode_alert_counts: BoundedLru<(String, String), u32>,
    /// Dirty flag set whenever any state visible in [`AttentionSnapshot`] changes during `apply()`.
    /// Eliminates O(N log N) double-snapshot cloning and sorting on no-op events.
    snapshot_dirty: bool,
}

impl Default for AttentionKernel {
    fn default() -> Self {
        Self::new(NotificationSettings::default())
    }
}

impl AttentionKernel {
    pub fn new(settings: NotificationSettings) -> Self {
        Self {
            items: BTreeMap::new(),
            presence: DesktopPresenceMap::new(),
            settings: settings.normalized(),
            mutes: MuteStore::new(),
            surface_claims: BoundedLru::new(SURFACE_CLAIM_CAPACITY),
            diagnostics: NotificationDiagnostics::default(),
            revision: 0,
            bell_sources: BTreeMap::new(),
            last_bell_ms: BTreeMap::new(),
            last_agent_completed_ms: BTreeMap::new(),
            last_chatty_prompt: None,
            last_synced_presence: Some((false, false, None, false)),
            last_presence_sync_ms: None,
            last_published_badge: Some(0),
            last_scheduled_wake: None,
            delivered_mobile_push_keys: BTreeMap::new(),
            episode_alert_counts: BoundedLru::new(EPISODE_ALERT_CAPACITY),
            snapshot_dirty: false,
        }
    }

    #[inline]
    fn is_snapshot_visible(status: &AttentionStatus) -> bool {
        matches!(
            status,
            AttentionStatus::Active | AttentionStatus::Snoozed { .. }
        )
    }

    fn insert_item(&mut self, key: AttentionKey, item: AttentionItem) {
        let new_visible = Self::is_snapshot_visible(&item.status);
        let prev = self.items.insert(key.clone(), item);
        let prev_visible = prev
            .as_ref()
            .is_some_and(|p| Self::is_snapshot_visible(&p.status));
        if new_visible != prev_visible || (new_visible && prev.as_ref() != self.items.get(&key)) {
            self.snapshot_dirty = true;
        }
    }

    fn remove_item_entry(&mut self, key: &AttentionKey) -> Option<AttentionItem> {
        let removed = self.items.remove(key);
        if removed
            .as_ref()
            .is_some_and(|item| Self::is_snapshot_visible(&item.status))
        {
            self.snapshot_dirty = true;
        }
        removed
    }

    fn set_chatty_prompt(&mut self, prompt: ChattyPrompt) {
        if self.last_chatty_prompt.as_ref() != Some(&prompt) {
            self.last_chatty_prompt = Some(prompt);
            self.snapshot_dirty = true;
        }
    }

    fn is_test_probe(key: &AttentionKey) -> bool {
        matches!(
            key,
            AttentionKey::System {
                kind: SystemNoticeKind::TestProbe,
                ..
            }
        )
    }

    fn is_ephemeral_system_key(key: &AttentionKey) -> bool {
        matches!(
            key,
            AttentionKey::System {
                kind: SystemNoticeKind::Mcp
                    | SystemNoticeKind::TestProbe
                    | SystemNoticeKind::SessionDied,
                ..
            }
        )
    }

    fn kind_alert_enabled(&self, key: &AttentionKey, kind: AttentionKind) -> bool {
        if Self::is_test_probe(key) {
            return true;
        }
        if !self.settings.enabled || self.settings.privacy_silence {
            return false;
        }
        match kind {
            AttentionKind::Bell => self.bell_source_enabled(self.bell_sources.get(key).copied()),
            AttentionKind::Approval
            | AttentionKind::Question
            | AttentionKind::Failed
            | AttentionKind::Completed => {
                if matches!(key, AttentionKey::Session { .. }) {
                    self.settings.agent_task_complete
                } else {
                    true
                }
            }
            AttentionKind::Mail | AttentionKind::System | AttentionKind::SessionDied => true,
        }
    }

    /// The setting that governs a `Bell` item raised by `source`; `None` is a BEL.
    fn bell_source_enabled(&self, source: Option<BellSource>) -> bool {
        match source {
            None => self.settings.terminal_bell,
            Some(BellSource::Osc) => self.settings.osc_notifications,
            Some(BellSource::CommandFinish) => self.settings.notify_on_finish,
        }
    }

    /// Whether an alert from `source` tells the user nothing new: shells and scripts often ring
    /// or notify right when a command ends, so a finished command and any other terminal alert
    /// within the coalesce window share the banner that came first.
    fn repeats_finished_command(
        &self,
        key: &AttentionKey,
        source: Option<BellSource>,
        now_ms: u64,
    ) -> bool {
        let recent_banner = self.items.get(key).is_some_and(|item| {
            item.kind == AttentionKind::Bell
                && item.banner_shown
                && now_ms.saturating_sub(item.created_at_ms) < BELL_COALESCE_WINDOW_MS
        });
        recent_banner
            && (source == Some(BellSource::CommandFinish)
                || self.bell_sources.get(key) == Some(&BellSource::CommandFinish))
    }

    fn prune_key_state(&mut self, key: &AttentionKey) {
        self.bell_sources.remove(key);
        self.last_bell_ms.remove(key);
        self.last_agent_completed_ms.remove(key);
        self.delivered_mobile_push_keys.remove(&key.stable_id());
        if let Some(sr) = key.session_ref() {
            self.mutes.prune_key(&sr);
        }
    }

    fn evict_excess_ephemeral_system_items(&mut self, effects: &mut Vec<KernelEffect>) {
        let mut ephemeral: Vec<(u64, u64, AttentionKey)> = self
            .items
            .iter()
            .filter(|(k, _)| Self::is_ephemeral_system_key(k))
            .map(|(k, item)| (item.updated_at_ms, item.created_at_ms, k.clone()))
            .collect();
        if ephemeral.len() <= MAX_EPHEMERAL_SYSTEM_ITEMS {
            return;
        }
        ephemeral.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let excess = ephemeral.len() - MAX_EPHEMERAL_SYSTEM_ITEMS;
        for (_, _, evict_key) in ephemeral.into_iter().take(excess) {
            self.prune_key_state(&evict_key);
            if let Some(evicted) = self.remove_item_entry(&evict_key) {
                if evicted.banner_shown {
                    effects.push(KernelEffect::WithdrawDesktopBanner { key: evict_key });
                }
            }
        }
    }

    fn suppressed_by_privacy_silence(&self, key: &AttentionKey) -> bool {
        self.settings.privacy_silence && !Self::is_test_probe(key)
    }

    pub fn record_mobile_push_delivered(&mut self, structural_key: &str, device_id: &str) {
        let entry = self
            .delivered_mobile_push_keys
            .entry(structural_key.to_string())
            .or_default();
        if !entry.iter().any(|d| d == device_id) {
            entry.push(device_id.to_string());
        }
    }

    pub fn active_banner_count(&self) -> usize {
        self.items.values().filter(|item| item.banner_shown).count()
    }

    pub fn alerts_for_episode(&self, key: &AttentionKey, episode_id: &str) -> u32 {
        self.episode_alert_counts
            .get(&(key.stable_id(), episode_id.to_string()))
            .copied()
            .unwrap_or(0)
    }

    fn record_episode_alert(&mut self, key: &AttentionKey, episode_id: &str) {
        let k = (key.stable_id(), episode_id.to_string());
        let next = self.episode_alert_counts.get(&k).copied().unwrap_or(0) + 1;
        self.episode_alert_counts.insert(k, next);
    }

    pub fn compute_counts(&self) -> AttentionCounts {
        let mut counts = AttentionCounts::default();
        for item in self.items.values() {
            if !item.status.is_active() {
                continue;
            }
            let counts_as_bell_or_osc = item.kind != AttentionKind::Bell
                || self.settings.terminal_bell
                || self.bell_sources.contains_key(&item.key);

            match item.shelf {
                AttentionShelf::Stage => counts.inbox_stage += 1,
                AttentionShelf::Center => counts.inbox_center += 1,
            }
            if item.kind.is_needs_you() {
                counts.supervisor_needs_you += 1;
            }
            match &item.key {
                AttentionKey::Session { .. } => {
                    if counts_as_bell_or_osc {
                        counts.worktrees_badge += 1;
                        counts.dock_badge += 1;
                    }
                }
                AttentionKey::BrowserApproval { .. } => {
                    counts.dock_badge += 1;
                }
                AttentionKey::Mail { .. } => {
                    counts.mail_badge += 1;
                    if self.settings.include_mail_in_dock_badge {
                        counts.dock_badge += 1;
                    }
                }
                _ => {}
            }
        }
        counts.tray_count = counts.dock_badge;
        counts
    }

    pub fn snapshot(&self) -> AttentionSnapshot {
        let counts = self.compute_counts();
        let mut items: Vec<AttentionItem> = self
            .items
            .values()
            .filter(|item| {
                matches!(
                    item.status,
                    AttentionStatus::Active | AttentionStatus::Snoozed { .. }
                )
            })
            .cloned()
            .collect();
        items.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.key.cmp(&b.key))
        });

        let mut stage = Vec::new();
        let mut center = Vec::new();
        for item in &items {
            if item.status.is_active() {
                match item.shelf {
                    AttentionShelf::Stage => stage.push(item.clone()),
                    AttentionShelf::Center => center.push(item.clone()),
                }
            }
        }

        AttentionSnapshot {
            revision: self.revision,
            items,
            stage,
            center,
            counts,
            chatty_prompt: self.last_chatty_prompt.clone(),
            muted_sessions: self.mutes.muted_list(),
        }
    }

    pub fn apply(&mut self, input: AttentionInput, now_ms: u64) -> Vec<KernelEffect> {
        tracing::trace!(now_ms, "AttentionKernel::apply");
        let mut effects = Vec::new();

        match input {
            AttentionInput::SessionState {
                key,
                episode_id,
                kind,
                title,
                body,
                workspace_label,
                worktree_label,
                agent_label,
                target,
                prompt_action,
                turn_duration_ms,
                suppressed,
                initial_triage,
            } => {
                self.handle_session_state(
                    key,
                    episode_id,
                    kind,
                    title,
                    body,
                    workspace_label,
                    worktree_label,
                    agent_label,
                    target,
                    prompt_action,
                    turn_duration_ms,
                    suppressed,
                    initial_triage,
                    now_ms,
                    &mut effects,
                );
            }
            AttentionInput::TerminalBell {
                key,
                title,
                body,
                workspace_label,
                worktree_label,
                target,
            } => {
                self.handle_terminal_bell(
                    key,
                    title,
                    body,
                    workspace_label,
                    worktree_label,
                    target,
                    now_ms,
                    &mut effects,
                );
            }
            AttentionInput::OscNotification {
                key,
                title,
                body,
                target,
            } => {
                self.handle_shell_alert(
                    BellSource::Osc,
                    key,
                    title,
                    body,
                    None,
                    target,
                    now_ms,
                    &mut effects,
                );
            }
            AttentionInput::CommandFinished {
                key,
                title,
                body,
                workspace_label,
                target,
            } => {
                self.handle_shell_alert(
                    BellSource::CommandFinish,
                    key,
                    title,
                    body,
                    workspace_label,
                    target,
                    now_ms,
                    &mut effects,
                );
            }
            AttentionInput::LocalSubmit {
                key,
                kind,
                title,
                body,
                episode_id,
                target,
            } => {
                self.handle_local_submit(
                    key,
                    kind,
                    title,
                    body,
                    episode_id,
                    target,
                    now_ms,
                    &mut effects,
                );
            }
            AttentionInput::SessionExited {
                key,
                title,
                body,
                workspace_label,
                agent_label,
                target,
            } => {
                self.handle_session_exited(
                    key,
                    title,
                    body,
                    workspace_label,
                    agent_label,
                    target,
                    now_ms,
                    &mut effects,
                );
            }
            AttentionInput::RemoveItem { key } => {
                self.remove_item(&key, now_ms, &mut effects);
            }
            AttentionInput::MoveItem {
                from,
                to,
                seen_at_ms,
            } => {
                self.move_item(&from, to, seen_at_ms, now_ms, &mut effects);
            }
            AttentionInput::WindowFocus {
                window_label,
                focused,
            } => {
                if self.presence.set_focus(&window_label, focused, now_ms) {
                    self.push_diag(
                        now_ms,
                        "window_focus",
                        None,
                        if focused { "focused" } else { "blurred" },
                        Some(window_label),
                    );
                }
            }
            AttentionInput::WindowClosed { window_label } => {
                if self.presence.remove_window(&window_label) {
                    self.push_diag(now_ms, "window_closed", None, "removed", Some(window_label));
                }
            }
            AttentionInput::Observe {
                window_label,
                activity_mode,
                active_session_ref,
                interacted_at_ms,
            } => {
                self.handle_observe(
                    window_label,
                    activity_mode,
                    active_session_ref,
                    interacted_at_ms,
                    now_ms,
                    &mut effects,
                );
            }
            AttentionInput::Action(action) => {
                self.handle_action(action, now_ms, &mut effects);
            }
            AttentionInput::UpdateSettings(next) => {
                let was_silenced = self.settings.privacy_silence;
                let prev_terminal_bell = self.settings.terminal_bell;
                let prev_include_mail = self.settings.include_mail_in_dock_badge;
                self.settings = next.normalized();
                if !was_silenced && self.settings.privacy_silence {
                    let mut withdrew_visible = false;
                    let keys_to_withdraw: Vec<AttentionKey> = self
                        .items
                        .iter_mut()
                        .filter_map(|(key, item)| {
                            if item.banner_shown && !Self::is_test_probe(key) {
                                item.banner_shown = false;
                                if Self::is_snapshot_visible(&item.status) {
                                    withdrew_visible = true;
                                }
                                Some(key.clone())
                            } else {
                                None
                            }
                        })
                        .collect();
                    if withdrew_visible {
                        self.snapshot_dirty = true;
                    }
                    for key in keys_to_withdraw {
                        effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
                        self.push_diag(
                            now_ms,
                            "privacy_silence",
                            Some(key),
                            "suppressed: privacy_silence",
                            None,
                        );
                    }
                }
                if self.settings.terminal_bell != prev_terminal_bell
                    && self.items.values().any(|item| {
                        item.status.is_active()
                            && matches!(item.key, AttentionKey::Session { .. })
                            && item.kind == AttentionKind::Bell
                            && !self.bell_sources.contains_key(&item.key)
                    })
                {
                    self.snapshot_dirty = true;
                }
                if self.settings.include_mail_in_dock_badge != prev_include_mail
                    && self.items.values().any(|item| {
                        item.status.is_active() && matches!(item.key, AttentionKey::Mail { .. })
                    })
                {
                    self.snapshot_dirty = true;
                }
                self.push_diag(now_ms, "settings_updated", None, "applied", None);
            }
            AttentionInput::Tick => {
                self.handle_tick(now_ms, &mut effects);
            }
        }

        self.maybe_emit_presence_sync(now_ms, &mut effects);
        self.maybe_emit_snapshot_and_badge(&mut effects);
        self.maybe_emit_next_timer(now_ms, &mut effects);
        effects
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_session_state(
        &mut self,
        key: AttentionKey,
        episode_id: Option<String>,
        kind: Option<AttentionKind>,
        title: String,
        body: String,
        workspace_label: Option<String>,
        worktree_label: Option<String>,
        agent_label: Option<String>,
        target: Option<NavigationTarget>,
        prompt_action: Option<PromptAction>,
        turn_duration_ms: Option<u64>,
        suppressed: bool,
        initial_triage: Option<InitialTriage>,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        if self.is_dead(&key) {
            self.push_diag(now_ms, "session_state", Some(key), "noop_dead", None);
            return;
        }
        let Some(kind) = kind else {
            self.prune_key_state(&key);
            // Returning to working/idle with no unread attention cancels PendingSettle without residue
            // and withdraws any live banner for the session.
            if let Some(existing) = self.remove_item_entry(&key) {
                if existing.banner_shown {
                    effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
                }
                self.push_diag(
                    now_ms,
                    "session_cleared",
                    Some(key),
                    match existing.status {
                        AttentionStatus::PendingSettle { .. } => "pending_settle_cancelled",
                        _ => "withdrawn",
                    },
                    None,
                );
            }
            return;
        };

        let target_triage_status = match initial_triage {
            Some(InitialTriage::Settled) => Some(AttentionStatus::Settled),
            Some(InitialTriage::Snoozed { until_ms }) if until_ms > now_ms => {
                Some(AttentionStatus::Snoozed { until_ms })
            }
            _ => None,
        };

        // Check idempotency for exact same active/pending/acknowledged/snoozed/settled episode.
        if let Some(existing) = self.items.get(&key) {
            if existing.kind == kind && existing.episode_id == episode_id {
                match &target_triage_status {
                    Some(desired) if &existing.status == desired => return,
                    Some(_) => {}
                    None if matches!(
                        existing.status,
                        AttentionStatus::PendingSettle { .. }
                            | AttentionStatus::Active
                            | AttentionStatus::Acknowledged
                            | AttentionStatus::Snoozed { .. }
                            | AttentionStatus::Settled
                    ) =>
                    {
                        return;
                    }
                    None => {}
                }
            }
        }

        let session_ref = key.session_ref();
        let muted = session_ref
            .as_deref()
            .is_some_and(|sr| self.mutes.is_muted(sr));
        let observed = self.presence.is_key_observed(&key, now_ms);

        // Coalesce with a recent *actually shown* Bell banner (< 1500ms).
        let upgrade_recent_bell = self.items.get(&key).is_some_and(|existing| {
            existing.kind == AttentionKind::Bell
                && !self.bell_sources.contains_key(&key)
                && existing.banner_shown
                && now_ms.saturating_sub(existing.created_at_ms) < BELL_COALESCE_WINDOW_MS
        });

        if self.bell_sources.remove(&key).is_some()
            && !self.settings.terminal_bell
            && self
                .items
                .get(&key)
                .is_some_and(|i| i.status.is_active() && i.kind == AttentionKind::Bell)
        {
            self.snapshot_dirty = true;
        }

        if let Some(status) = target_triage_status {
            let prev_banner = self.items.get(&key).is_some_and(|i| i.banner_shown);
            if prev_banner {
                effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
            }
            let created_at_ms = self
                .items
                .get(&key)
                .filter(|e| e.kind == kind && e.episode_id == episode_id)
                .map_or(now_ms, |e| e.created_at_ms);
            let outcome = match status {
                AttentionStatus::Settled => "initial_triage_settled",
                AttentionStatus::Snoozed { .. } => "initial_triage_snoozed",
                _ => "suppressed_restore",
            };
            let item = AttentionItem {
                key: key.clone(),
                kind,
                shelf: kind.default_shelf(),
                status,
                title,
                body,
                episode_id,
                workspace_label,
                worktree_label,
                agent_label,
                target,
                prompt_action,
                created_at_ms,
                updated_at_ms: now_ms,
                turn_duration_ms,
                banner_shown: false,
                muted,
            };
            self.insert_item(key.clone(), item);
            self.push_diag(now_ms, "session_state", Some(key), outcome, None);
            return;
        }

        if suppressed {
            let prev_banner = self.items.get(&key).is_some_and(|i| i.banner_shown);
            if prev_banner {
                effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
            }
            let item = AttentionItem {
                key: key.clone(),
                kind,
                shelf: kind.default_shelf(),
                status: if observed {
                    AttentionStatus::Acknowledged
                } else {
                    AttentionStatus::Active
                },
                title,
                body,
                episode_id,
                workspace_label,
                worktree_label,
                agent_label,
                target,
                prompt_action,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
                turn_duration_ms,
                banner_shown: false,
                muted,
            };
            self.insert_item(key.clone(), item);
            self.push_diag(
                now_ms,
                "session_state",
                Some(key),
                "suppressed_restore",
                None,
            );
            return;
        }

        if observed {
            let prev_banner = self.items.get(&key).is_some_and(|i| i.banner_shown);
            if prev_banner {
                effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
            }
            if matches!(key, AttentionKey::Session { .. }) {
                effects.push(KernelEffect::ForwardAckToDaemon {
                    key: key.clone(),
                    episode_id: episode_id.clone(),
                });
            }
            let item = AttentionItem {
                key: key.clone(),
                kind,
                shelf: kind.default_shelf(),
                status: AttentionStatus::Acknowledged,
                title,
                body,
                episode_id,
                workspace_label,
                worktree_label,
                agent_label,
                target,
                prompt_action,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
                turn_duration_ms,
                banner_shown: false,
                muted,
            };
            self.insert_item(key.clone(), item);
            self.push_diag(now_ms, "session_state", Some(key), "observed_acked", None);
            return;
        }

        if upgrade_recent_bell {
            let mut item = AttentionItem {
                key: key.clone(),
                kind,
                shelf: kind.default_shelf(),
                status: AttentionStatus::Active,
                title: title.clone(),
                body: body.clone(),
                episode_id: episode_id.clone(),
                workspace_label,
                worktree_label,
                agent_label,
                target: target.clone(),
                prompt_action: prompt_action.clone(),
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
                turn_duration_ms,
                banner_shown: true,
                muted,
            };
            if kind == AttentionKind::Completed {
                self.last_agent_completed_ms.insert(key.clone(), now_ms);
            }
            if !muted
                && self.settings.enabled
                && self.settings.agent_task_complete
                && !self.settings.privacy_silence
            {
                if let Some(ref ep) = episode_id {
                    self.record_episode_alert(&key, ep);
                }
                effects.push(KernelEffect::ShowDesktopBanner {
                    key: key.clone(),
                    content: BannerContent {
                        title,
                        body,
                        target,
                        prompt_action,
                    },
                    present_in_foreground: true,
                    sound: false,
                });
            } else {
                item.banner_shown = false;
                effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
            }
            let outcome = if self.settings.privacy_silence {
                "suppressed: privacy_silence"
            } else {
                "upgraded_recent_bell_silently"
            };
            self.insert_item(key.clone(), item);
            self.push_diag(now_ms, "session_state", Some(key), outcome, episode_id);
            return;
        }

        if kind == AttentionKind::Completed {
            self.last_agent_completed_ms.insert(key.clone(), now_ms);
            let prev_banner = self.items.get(&key).is_some_and(|i| i.banner_shown);
            if prev_banner {
                effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
            }
            let fires_at_ms = now_ms.saturating_add(DONE_SETTLE_MS);
            let item = AttentionItem {
                key: key.clone(),
                kind,
                shelf: kind.default_shelf(),
                status: AttentionStatus::PendingSettle { fires_at_ms },
                title,
                body,
                episode_id,
                workspace_label,
                worktree_label,
                agent_label,
                target,
                prompt_action,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
                turn_duration_ms,
                banner_shown: false,
                muted,
            };
            self.insert_item(key.clone(), item);
            self.push_diag(now_ms, "session_state", Some(key), "pending_settle", None);
            return;
        }

        // NeedsYou (`Approval | Question | Failed`) fires immediately.
        let prev_banner = self.items.get(&key).is_some_and(|i| i.banner_shown);
        let mut banner_shown = false;
        if !muted
            && self.settings.enabled
            && self.settings.agent_task_complete
            && !self.settings.privacy_silence
        {
            self.emit_banner_and_sound(
                &key,
                episode_id.as_deref(),
                &title,
                &body,
                target.clone(),
                prompt_action.clone(),
                true,
                now_ms,
                effects,
            );
            banner_shown = true;
            if let Some(sr) = session_ref.as_deref() {
                if let Some(prompt) = self.mutes.record_background_alert(sr, now_ms) {
                    self.set_chatty_prompt(prompt);
                }
            }
        } else if prev_banner {
            effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
        }
        let item = AttentionItem {
            key: key.clone(),
            kind,
            shelf: kind.default_shelf(),
            status: AttentionStatus::Active,
            title,
            body,
            episode_id,
            workspace_label,
            worktree_label,
            agent_label,
            target,
            prompt_action,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            turn_duration_ms,
            banner_shown,
            muted,
        };
        self.insert_item(key.clone(), item);
        self.push_diag(
            now_ms,
            "session_state",
            Some(key),
            if banner_shown {
                "needs_you_banner_shown"
            } else if self.settings.privacy_silence {
                "suppressed: privacy_silence"
            } else {
                "needs_you_active_silent"
            },
            None,
        );
    }

    fn is_dead(&self, key: &AttentionKey) -> bool {
        self.items
            .get(key)
            .is_some_and(|item| item.kind == AttentionKind::SessionDied)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_session_exited(
        &mut self,
        key: AttentionKey,
        title: String,
        body: String,
        workspace_label: Option<String>,
        agent_label: Option<String>,
        target: Option<NavigationTarget>,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        if self.is_dead(&key) {
            self.push_diag(now_ms, "session_exited", Some(key), "noop_repeat", None);
            return;
        }
        let muted = key
            .session_ref()
            .is_some_and(|session_ref| self.mutes.is_muted(&session_ref));
        let observed = self.presence.is_key_observed(&key, now_ms);
        let banner_shown =
            !observed && !muted && self.kind_alert_enabled(&key, AttentionKind::SessionDied);
        // Whatever the session asked for last can no longer be answered.
        self.bell_sources.remove(&key);
        if banner_shown {
            self.emit_banner_and_sound(
                &key,
                None,
                &title,
                &body,
                target.clone(),
                None,
                true,
                now_ms,
                effects,
            );
        } else if self.items.get(&key).is_some_and(|item| item.banner_shown) {
            effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
        }
        let item = AttentionItem {
            key: key.clone(),
            kind: AttentionKind::SessionDied,
            shelf: AttentionKind::SessionDied.default_shelf(),
            status: if observed {
                AttentionStatus::Acknowledged
            } else {
                AttentionStatus::Active
            },
            title,
            body,
            episode_id: None,
            workspace_label,
            worktree_label: None,
            agent_label,
            target,
            prompt_action: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            turn_duration_ms: None,
            banner_shown,
            muted,
        };
        self.insert_item(key.clone(), item);
        self.push_diag(
            now_ms,
            "session_exited",
            Some(key),
            if observed {
                "observed_acked"
            } else if banner_shown {
                "banner_shown"
            } else if self.settings.privacy_silence {
                "suppressed: privacy_silence"
            } else {
                "active_silent"
            },
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_terminal_bell(
        &mut self,
        key: AttentionKey,
        title: String,
        body: String,
        workspace_label: Option<String>,
        worktree_label: Option<String>,
        target: Option<NavigationTarget>,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        // Strict no-op when master or terminal_bell is disabled: never interferes with agent completions.
        if !self.settings.enabled || !self.settings.terminal_bell {
            self.push_diag(now_ms, "terminal_bell", Some(key), "noop_disabled", None);
            return;
        }
        if self.presence.is_key_observed(&key, now_ms) {
            self.push_diag(now_ms, "terminal_bell", Some(key), "noop_observed", None);
            return;
        }
        // A richer active/pending item or recent agent completion wins.
        if self.items.get(&key).is_some_and(|existing| {
            existing.kind.outranks_bell() && existing.status.is_pending_or_active()
        }) {
            self.push_diag(
                now_ms,
                "terminal_bell",
                Some(key),
                "noop_richer_item_active",
                None,
            );
            return;
        }
        if self
            .last_agent_completed_ms
            .get(&key)
            .is_some_and(|ts| now_ms.saturating_sub(*ts) < BELL_COALESCE_WINDOW_MS)
        {
            self.push_diag(
                now_ms,
                "terminal_bell",
                Some(key),
                "noop_recent_agent_completion",
                None,
            );
            return;
        }
        if self.repeats_finished_command(&key, None, now_ms) {
            self.push_diag(
                now_ms,
                "terminal_bell",
                Some(key),
                "noop_recent_command_finish",
                None,
            );
            return;
        }
        if self
            .last_bell_ms
            .get(&key)
            .is_some_and(|ts| now_ms.saturating_sub(*ts) < BELL_THROTTLE_MS)
        {
            self.push_diag(now_ms, "terminal_bell", Some(key), "noop_throttled", None);
            return;
        }

        self.last_bell_ms.insert(key.clone(), now_ms);
        if self.bell_sources.remove(&key).is_some()
            && !self.settings.terminal_bell
            && self
                .items
                .get(&key)
                .is_some_and(|i| i.status.is_active() && i.kind == AttentionKind::Bell)
        {
            self.snapshot_dirty = true;
        }
        let session_ref = key.session_ref();
        let muted = session_ref
            .as_deref()
            .is_some_and(|sr| self.mutes.is_muted(sr));
        let prev_banner = self.items.get(&key).is_some_and(|i| i.banner_shown);
        let mut banner_shown = false;
        if !muted && !self.settings.privacy_silence {
            self.emit_banner_and_sound(
                &key,
                None,
                &title,
                &body,
                target.clone(),
                None,
                true,
                now_ms,
                effects,
            );
            banner_shown = true;
            if let Some(sr) = session_ref.as_deref() {
                if let Some(prompt) = self.mutes.record_background_alert(sr, now_ms) {
                    self.set_chatty_prompt(prompt);
                }
            }
        } else if prev_banner {
            effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
        }

        let item = AttentionItem {
            key: key.clone(),
            kind: AttentionKind::Bell,
            shelf: AttentionKind::Bell.default_shelf(),
            status: AttentionStatus::Active,
            title,
            body,
            episode_id: None,
            workspace_label,
            worktree_label,
            agent_label: None,
            target,
            prompt_action: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            turn_duration_ms: None,
            banner_shown,
            muted,
        };
        self.insert_item(key.clone(), item);
        self.push_diag(
            now_ms,
            "terminal_bell",
            Some(key),
            if banner_shown {
                "banner_shown"
            } else if self.settings.privacy_silence {
                "suppressed: privacy_silence"
            } else {
                "muted_active"
            },
            None,
        );
    }

    /// An OSC 9/777 notification or a finished command.
    #[allow(clippy::too_many_arguments)]
    fn handle_shell_alert(
        &mut self,
        source: BellSource,
        key: AttentionKey,
        title: String,
        body: String,
        workspace_label: Option<String>,
        target: Option<NavigationTarget>,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        let diag_kind = match source {
            BellSource::Osc => "osc_notification",
            BellSource::CommandFinish => "command_finished",
        };
        if !self.settings.enabled || !self.bell_source_enabled(Some(source)) {
            self.push_diag(now_ms, diag_kind, Some(key), "noop_disabled", None);
            return;
        }
        if self.presence.is_key_observed(&key, now_ms) {
            self.push_diag(now_ms, diag_kind, Some(key), "noop_observed", None);
            return;
        }
        if self.items.get(&key).is_some_and(|existing| {
            existing.kind.outranks_bell() && existing.status.is_pending_or_active()
        }) {
            return;
        }
        // The agent that just reported its turn done is the command that ended.
        if source == BellSource::CommandFinish
            && self
                .last_agent_completed_ms
                .get(&key)
                .is_some_and(|ts| now_ms.saturating_sub(*ts) < BELL_COALESCE_WINDOW_MS)
        {
            self.push_diag(
                now_ms,
                diag_kind,
                Some(key),
                "noop_recent_agent_completion",
                None,
            );
            return;
        }
        if self.repeats_finished_command(&key, Some(source), now_ms) {
            self.push_diag(now_ms, diag_kind, Some(key), "noop_recent_alert", None);
            return;
        }
        let session_ref = key.session_ref();
        let muted = session_ref
            .as_deref()
            .is_some_and(|sr| self.mutes.is_muted(sr));
        let prev_banner = self.items.get(&key).is_some_and(|i| i.banner_shown);
        let mut banner_shown = false;
        if !muted && !self.settings.privacy_silence {
            self.emit_banner_and_sound(
                &key,
                None,
                &title,
                &body,
                target.clone(),
                None,
                true,
                now_ms,
                effects,
            );
            banner_shown = true;
            if let Some(sr) = session_ref.as_deref() {
                if let Some(prompt) = self.mutes.record_background_alert(sr, now_ms) {
                    self.set_chatty_prompt(prompt);
                }
            }
        } else if prev_banner {
            effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
        }
        if self.bell_sources.insert(key.clone(), source).is_none() && !self.settings.terminal_bell {
            self.snapshot_dirty = true;
        }
        let item = AttentionItem {
            key: key.clone(),
            kind: AttentionKind::Bell,
            shelf: AttentionShelf::Center,
            status: AttentionStatus::Active,
            title,
            body,
            episode_id: None,
            workspace_label,
            worktree_label: None,
            agent_label: None,
            target,
            prompt_action: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            turn_duration_ms: None,
            banner_shown,
            muted,
        };
        self.insert_item(key.clone(), item);
        self.push_diag(
            now_ms,
            diag_kind,
            Some(key),
            if banner_shown {
                "banner_shown"
            } else if self.settings.privacy_silence {
                "suppressed: privacy_silence"
            } else {
                "muted_active"
            },
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_local_submit(
        &mut self,
        key: AttentionKey,
        kind: AttentionKind,
        title: String,
        body: String,
        episode_id: Option<String>,
        target: Option<NavigationTarget>,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        if episode_id.is_some() {
            if let Some(existing) = self.items.get(&key) {
                if existing.kind == kind && existing.episode_id == episode_id {
                    return;
                }
            }
        }

        let force_foreground = matches!(
            &key,
            AttentionKey::System { kind: sk, .. } if sk.always_present_in_foreground()
        );
        let is_test_probe = Self::is_test_probe(&key);
        let observed = !force_foreground && self.presence.is_key_observed(&key, now_ms);
        let prev_banner = self.items.get(&key).is_some_and(|i| i.banner_shown);

        if observed {
            if prev_banner {
                effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
            }
            let item = AttentionItem {
                key: key.clone(),
                kind,
                shelf: kind.default_shelf(),
                status: AttentionStatus::Acknowledged,
                title,
                body,
                episode_id,
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target,
                prompt_action: None,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
                turn_duration_ms: None,
                banner_shown: false,
                muted: false,
            };
            self.insert_item(key.clone(), item);
            self.push_diag(now_ms, "local_submit", Some(key), "observed_acked", None);
            return;
        }

        let should_banner =
            is_test_probe || (self.settings.enabled && !self.settings.privacy_silence);
        let mut banner_shown = false;
        if should_banner {
            self.emit_banner_and_sound(
                &key,
                episode_id.as_deref(),
                &title,
                &body,
                target.clone(),
                None,
                force_foreground || !observed,
                now_ms,
                effects,
            );
            banner_shown = true;
        } else if prev_banner {
            effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
        }
        let item = AttentionItem {
            key: key.clone(),
            kind,
            shelf: kind.default_shelf(),
            status: AttentionStatus::Active,
            title,
            body,
            episode_id,
            workspace_label: None,
            worktree_label: None,
            agent_label: None,
            target,
            prompt_action: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            turn_duration_ms: None,
            banner_shown,
            muted: false,
        };
        self.insert_item(key.clone(), item);
        if Self::is_ephemeral_system_key(&key) {
            self.evict_excess_ephemeral_system_items(effects);
        }
        self.push_diag(
            now_ms,
            "local_submit",
            Some(key),
            if banner_shown {
                "banner_shown"
            } else if !is_test_probe && self.settings.privacy_silence {
                "suppressed: privacy_silence"
            } else {
                "active_silent"
            },
            None,
        );
    }

    fn remove_item(&mut self, key: &AttentionKey, now_ms: u64, effects: &mut Vec<KernelEffect>) {
        self.prune_key_state(key);
        if let Some(removed) = self.remove_item_entry(key) {
            if removed.banner_shown {
                effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
            }
            self.push_diag(
                now_ms,
                "remove_item",
                Some(key.clone()),
                "removed",
                removed.episode_id,
            );
        }
    }

    fn move_item(
        &mut self,
        from: &AttentionKey,
        to: AttentionKey,
        seen_at_ms: Option<u64>,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        if let (Some(old_ref), Some(new_ref)) = (from.session_ref(), to.session_ref()) {
            if old_ref != new_ref && self.mutes.is_muted(&old_ref) {
                self.mutes.set_muted(&old_ref, false);
                self.mutes.set_muted(&new_ref, true);
                self.snapshot_dirty = true;
            }
        }
        let bell_source = self.bell_sources.get(from).copied();
        self.prune_key_state(from);
        let Some(mut item) = self.remove_item_entry(from) else {
            return;
        };
        if item.banner_shown {
            effects.push(KernelEffect::WithdrawDesktopBanner { key: from.clone() });
        }
        let is_open = |item: &AttentionItem| {
            item.status.is_pending_or_active()
                || matches!(item.status, AttentionStatus::Snoozed { .. })
        };
        let superseded = self.items.get(&to).is_some_and(|existing| {
            let same_episode = existing.kind == item.kind
                && existing.episode_id.is_some()
                && existing.episode_id == item.episode_id;
            if same_episode || !is_open(&item) {
                return true;
            }
            // An open agent or death item outranks a bell, as it does when the bell arrives.
            if is_open(existing) && existing.kind.outranks_bell() != item.kind.outranks_bell() {
                return existing.kind.outranks_bell();
            }
            existing.updated_at_ms >= item.updated_at_ms
        });
        if superseded {
            self.push_diag(
                now_ms,
                "move_item",
                Some(from.clone()),
                "superseded",
                item.episode_id,
            );
            return;
        }
        if self
            .items
            .get(&to)
            .is_some_and(|replaced| replaced.banner_shown)
        {
            effects.push(KernelEffect::WithdrawDesktopBanner { key: to.clone() });
        }
        let seen = self.presence.is_key_observed(&to, now_ms)
            || seen_at_ms.is_some_and(|seen_at_ms| seen_at_ms >= item.updated_at_ms);
        item.key = to.clone();
        item.muted = to
            .session_ref()
            .is_some_and(|session_ref| self.mutes.is_muted(&session_ref));
        if let (
            Some(NavigationTarget::Session {
                host_id,
                backend_session_id,
                ..
            }),
            AttentionKey::Session {
                host_id: new_host,
                backend_session_id: new_session,
            },
        ) = (&mut item.target, &to)
        {
            host_id.clone_from(new_host);
            backend_session_id.clone_from(new_session);
        }
        // The banner is known to the OS by its key, so it is shown again under the new one.
        item.banner_shown = item.banner_shown
            && !seen
            && !item.muted
            && self.settings.enabled
            && !self.settings.privacy_silence;
        if item.banner_shown {
            effects.push(KernelEffect::ShowDesktopBanner {
                key: to.clone(),
                content: BannerContent {
                    title: item.title.clone(),
                    body: item.body.clone(),
                    target: item.target.clone(),
                    prompt_action: item.prompt_action.clone(),
                },
                present_in_foreground: false,
                sound: false,
            });
        }
        let counted_without_bell = match bell_source {
            Some(source) => self.bell_sources.insert(to.clone(), source),
            None => self.bell_sources.remove(&to),
        };
        if counted_without_bell.is_some() != bell_source.is_some()
            && !self.settings.terminal_bell
            && item.status.is_active()
            && item.kind == AttentionKind::Bell
        {
            self.snapshot_dirty = true;
        }
        let is_unread = item.status.is_pending_or_active();
        self.insert_item(to.clone(), item);
        self.push_diag(
            now_ms,
            "move_item",
            Some(to.clone()),
            "moved",
            from.session_ref(),
        );
        if seen && is_unread {
            self.acknowledge_key(&to, now_ms, "observed_auto_ack", effects);
        }
    }

    fn handle_observe(
        &mut self,
        window_label: String,
        activity_mode: String,
        active_session_ref: Option<String>,
        interacted_at_ms: Option<u64>,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        self.presence.observe(
            &window_label,
            activity_mode,
            active_session_ref,
            interacted_at_ms,
        );
        let Some(window) = self.presence.windows.get(&window_label) else {
            return;
        };
        // Only genuinely focused windows with human interaction may auto-acknowledge.
        if !window.is_active_at(now_ms) || interacted_at_ms.is_none() {
            return;
        }
        let matching_keys: Vec<AttentionKey> = self
            .items
            .iter()
            .filter(|(key, item)| item.status.is_pending_or_active() && window.matches_key(key))
            .map(|(key, _)| key.clone())
            .collect();

        for key in matching_keys {
            self.acknowledge_key(&key, now_ms, "observed_auto_ack", effects);
        }
    }

    fn handle_action(
        &mut self,
        action: AttentionAction,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        match action {
            AttentionAction::Acknowledge { key } => {
                self.acknowledge_key(&key, now_ms, "user_ack", effects);
            }
            AttentionAction::AcknowledgeAll => {
                let keys: Vec<AttentionKey> = self
                    .items
                    .iter()
                    .filter(|(_, item)| item.status.is_pending_or_active())
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in keys {
                    self.acknowledge_key(&key, now_ms, "user_ack_all", effects);
                }
            }
            AttentionAction::Snooze { key, until_ms } => {
                if let Some(item) = self.items.get_mut(&key) {
                    let had_banner = item.banner_shown;
                    let next_status = AttentionStatus::Snoozed { until_ms };
                    if item.status != next_status
                        || item.banner_shown
                        || item.updated_at_ms != now_ms
                    {
                        item.status = next_status;
                        item.banner_shown = false;
                        item.updated_at_ms = now_ms;
                        self.snapshot_dirty = true;
                    }
                    if had_banner {
                        effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
                    }
                    self.push_diag(now_ms, "action_snooze", Some(key), "snoozed", None);
                }
            }
            AttentionAction::Settle { key } => {
                if Self::is_ephemeral_system_key(&key) {
                    if let Some(removed) = self.remove_item_entry(&key) {
                        self.prune_key_state(&key);
                        if removed.banner_shown {
                            effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
                        }
                        self.push_diag(now_ms, "action_settle", Some(key), "settled", None);
                    }
                } else if let Some(item) = self.items.get_mut(&key) {
                    let was_visible = Self::is_snapshot_visible(&item.status);
                    let had_banner = item.banner_shown;
                    item.status = AttentionStatus::Settled;
                    item.banner_shown = false;
                    item.updated_at_ms = now_ms;
                    if was_visible {
                        self.snapshot_dirty = true;
                    }
                    if had_banner {
                        effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
                    }
                    self.push_diag(now_ms, "action_settle", Some(key), "settled", None);
                }
            }
            AttentionAction::MuteSession { session_ref, muted } => {
                if self.mutes.set_muted(&session_ref, muted) {
                    self.snapshot_dirty = true;
                }
                if let Some(prompt) = &mut self.last_chatty_prompt {
                    if prompt.session_ref == session_ref && prompt.muted != muted {
                        prompt.muted = muted;
                        self.snapshot_dirty = true;
                    }
                }
                let mut items_dirty = false;
                let keys_to_withdraw: Vec<AttentionKey> = self
                    .items
                    .iter_mut()
                    .filter_map(|(key, item)| {
                        if key.session_ref().as_deref() == Some(session_ref.as_str()) {
                            let visible = Self::is_snapshot_visible(&item.status);
                            if item.muted != muted {
                                item.muted = muted;
                                if visible {
                                    items_dirty = true;
                                }
                            }
                            if muted && item.banner_shown {
                                item.banner_shown = false;
                                if visible {
                                    items_dirty = true;
                                }
                                return Some(key.clone());
                            }
                        }
                        None
                    })
                    .collect();
                if items_dirty {
                    self.snapshot_dirty = true;
                }
                for key in keys_to_withdraw {
                    effects.push(KernelEffect::WithdrawDesktopBanner { key });
                }
                self.push_diag(
                    now_ms,
                    "action_mute",
                    None,
                    if muted { "muted" } else { "unmuted" },
                    Some(session_ref),
                );
            }
            AttentionAction::RespondPromptAction {
                session_ref,
                episode_id,
                choice,
            } => {
                effects.push(KernelEffect::ForwardPromptResponseToDaemon {
                    session_ref: session_ref.clone(),
                    episode_id: episode_id.clone(),
                    choice: choice.clone(),
                });
                let matching: Vec<AttentionKey> = self
                    .items
                    .iter()
                    .filter(|(key, item)| {
                        key.session_ref().as_deref() == Some(session_ref.as_str())
                            && item.episode_id.as_deref() == Some(episode_id.as_str())
                    })
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in matching {
                    self.acknowledge_key(&key, now_ms, "prompt_responded", effects);
                }
            }
        }
    }

    fn acknowledge_key(
        &mut self,
        key: &AttentionKey,
        now_ms: u64,
        reason: &str,
        effects: &mut Vec<KernelEffect>,
    ) {
        if Self::is_ephemeral_system_key(key) {
            let Some(removed) = self.remove_item_entry(key) else {
                return;
            };
            let had_banner = removed.banner_shown;
            let episode_id = removed.episode_id;
            if had_banner {
                effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
            }
            if let Some(ref ep) = episode_id {
                effects.push(KernelEffect::ForwardAckToDaemon {
                    key: key.clone(),
                    episode_id: Some(ep.clone()),
                });
            }
            let skey = key.stable_id();
            for device_id in select_clear_withdrawals(&mut self.delivered_mobile_push_keys, &skey) {
                effects.push(KernelEffect::EmitMobileClear {
                    device_id,
                    structural_key: skey.clone(),
                    loudness: AlertLoudness::Passive,
                });
            }
            self.prune_key_state(key);
            self.push_diag(now_ms, "acknowledge", Some(key.clone()), reason, episode_id);
            return;
        }
        let Some(item) = self.items.get_mut(key) else {
            return;
        };
        if matches!(
            item.status,
            AttentionStatus::Acknowledged | AttentionStatus::Settled
        ) && !item.banner_shown
        {
            return;
        }
        let was_visible = Self::is_snapshot_visible(&item.status);
        let had_banner = item.banner_shown;
        let episode_id = item.episode_id.clone();
        item.status = AttentionStatus::Acknowledged;
        item.banner_shown = false;
        item.updated_at_ms = now_ms;
        if was_visible {
            self.snapshot_dirty = true;
        }

        if had_banner {
            effects.push(KernelEffect::WithdrawDesktopBanner { key: key.clone() });
        }
        if let Some(ref ep) = episode_id {
            effects.push(KernelEffect::ForwardAckToDaemon {
                key: key.clone(),
                episode_id: Some(ep.clone()),
            });
        } else if matches!(key, AttentionKey::Session { .. }) {
            effects.push(KernelEffect::ForwardAckToDaemon {
                key: key.clone(),
                episode_id: None,
            });
        }
        let skey = key.stable_id();
        for device_id in select_clear_withdrawals(&mut self.delivered_mobile_push_keys, &skey) {
            effects.push(KernelEffect::EmitMobileClear {
                device_id,
                structural_key: skey.clone(),
                loudness: AlertLoudness::Passive,
            });
        }
        self.push_diag(now_ms, "acknowledge", Some(key.clone()), reason, episode_id);
    }

    fn handle_tick(&mut self, now_ms: u64, effects: &mut Vec<KernelEffect>) {
        // An early tick (e.g. bounded sleep cap / wake from laptop sleep) must never leave
        // pending timers disarmed because `maybe_emit_next_timer` saw the same `wake_at_ms`.
        self.last_scheduled_wake = None;

        self.last_bell_ms
            .retain(|_, ts| now_ms.saturating_sub(*ts) < BELL_THROTTLE_MS);
        self.last_agent_completed_ms
            .retain(|_, ts| now_ms.saturating_sub(*ts) < BELL_COALESCE_WINDOW_MS);
        self.mutes.expire_stale(now_ms);

        let due_settle: Vec<AttentionKey> = self
            .items
            .iter()
            .filter_map(|(key, item)| match item.status {
                AttentionStatus::PendingSettle { fires_at_ms } if fires_at_ms <= now_ms => {
                    Some(key.clone())
                }
                _ => None,
            })
            .collect();

        for key in due_settle {
            let observed = self.presence.is_key_observed(&key, now_ms);
            let Some(existing) = self.items.get(&key).cloned() else {
                continue;
            };
            if observed {
                if let Some(item) = self.items.get_mut(&key) {
                    item.status = AttentionStatus::Acknowledged;
                    item.banner_shown = false;
                    item.updated_at_ms = now_ms;
                }
                if matches!(key, AttentionKey::Session { .. }) {
                    effects.push(KernelEffect::ForwardAckToDaemon {
                        key: key.clone(),
                        episode_id: existing.episode_id.clone(),
                    });
                }
                self.push_diag(
                    now_ms,
                    "settle_fired",
                    Some(key),
                    "observed_acked",
                    existing.episode_id,
                );
                continue;
            }
            let session_ref = key.session_ref();
            let muted = existing.muted
                || session_ref
                    .as_deref()
                    .is_some_and(|sr| self.mutes.is_muted(sr));
            let mut banner_shown = false;
            if !muted
                && self.settings.enabled
                && self.settings.agent_task_complete
                && !self.settings.privacy_silence
            {
                self.emit_banner_and_sound(
                    &key,
                    existing.episode_id.as_deref(),
                    &existing.title,
                    &existing.body,
                    existing.target.clone(),
                    existing.prompt_action.clone(),
                    true,
                    now_ms,
                    effects,
                );
                banner_shown = true;
                if let Some(sr) = session_ref.as_deref() {
                    if let Some(prompt) = self.mutes.record_background_alert(sr, now_ms) {
                        self.set_chatty_prompt(prompt);
                    }
                }
            }
            if let Some(item) = self.items.get_mut(&key) {
                item.status = AttentionStatus::Active;
                item.banner_shown = banner_shown;
                item.muted = muted;
                item.updated_at_ms = now_ms;
                self.snapshot_dirty = true;
            }
            self.push_diag(
                now_ms,
                "settle_fired",
                Some(key),
                if banner_shown {
                    "banner_shown"
                } else if self.settings.privacy_silence {
                    "suppressed: privacy_silence"
                } else {
                    "active_silent"
                },
                existing.episode_id,
            );
        }

        let due_snooze: Vec<AttentionKey> = self
            .items
            .iter()
            .filter_map(|(key, item)| match item.status {
                AttentionStatus::Snoozed { until_ms } if until_ms <= now_ms => Some(key.clone()),
                _ => None,
            })
            .collect();

        for key in due_snooze {
            let observed = self.presence.is_key_observed(&key, now_ms);
            let Some(existing) = self.items.get(&key).cloned() else {
                continue;
            };
            if observed {
                if let Some(item) = self.items.get_mut(&key) {
                    item.status = AttentionStatus::Acknowledged;
                    item.banner_shown = false;
                    item.updated_at_ms = now_ms;
                    self.snapshot_dirty = true;
                }
                if matches!(key, AttentionKey::Session { .. }) {
                    effects.push(KernelEffect::ForwardAckToDaemon {
                        key: key.clone(),
                        episode_id: existing.episode_id.clone(),
                    });
                }
                self.push_diag(
                    now_ms,
                    "snooze_expired",
                    Some(key),
                    "observed_acked",
                    existing.episode_id,
                );
                continue;
            }
            let muted = existing.muted
                || key
                    .session_ref()
                    .as_deref()
                    .is_some_and(|sr| self.mutes.is_muted(sr));
            let is_test_probe = Self::is_test_probe(&key);
            let kind_enabled = self.kind_alert_enabled(&key, existing.kind);
            let mut banner_shown = false;
            if !muted && kind_enabled {
                // Snooze wakeup is a user-requested reminder rather than a new initial episode
                // alert, so passing `None` avoids double-counting `episode_alert_counts`.
                self.emit_banner_and_sound(
                    &key,
                    None,
                    &existing.title,
                    &existing.body,
                    existing.target.clone(),
                    existing.prompt_action.clone(),
                    true,
                    now_ms,
                    effects,
                );
                banner_shown = true;
            }
            if let Some(item) = self.items.get_mut(&key) {
                item.status = AttentionStatus::Active;
                item.banner_shown = banner_shown;
                item.muted = muted;
                item.updated_at_ms = now_ms;
                self.snapshot_dirty = true;
            }
            self.push_diag(
                now_ms,
                "snooze_expired",
                Some(key),
                if !banner_shown && !is_test_probe && self.settings.privacy_silence {
                    "suppressed: privacy_silence"
                } else {
                    "reactivated"
                },
                None,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_banner_and_sound(
        &mut self,
        key: &AttentionKey,
        episode_id: Option<&str>,
        title: &str,
        body: &str,
        target: Option<NavigationTarget>,
        prompt_action: Option<PromptAction>,
        present_in_foreground: bool,
        _now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        if self.suppressed_by_privacy_silence(key) {
            return;
        }
        if let Some(ep) = episode_id {
            self.record_episode_alert(key, ep);
        }
        let use_custom =
            self.settings.custom_sound_id == "custom" && self.settings.custom_sound_path.is_some();
        let system_sound = self.settings.custom_sound_id == "system";
        effects.push(KernelEffect::ShowDesktopBanner {
            key: key.clone(),
            content: BannerContent {
                title: title.to_string(),
                body: body.to_string(),
                target,
                prompt_action,
            },
            present_in_foreground,
            sound: system_sound,
        });
        if use_custom {
            let vol = (self.settings.custom_sound_volume.clamp(0.0, 1.0) * 100.0).round() as u8;
            effects.push(KernelEffect::PlayCustomSound {
                path: self.settings.custom_sound_path.clone(),
                volume_percent: vol,
                force: false,
            });
        }
    }

    fn maybe_emit_presence_sync(&mut self, now_ms: u64, effects: &mut Vec<KernelEffect>) {
        let any_focused = self.presence.any_focused();
        let active_recently = self.presence.is_desktop_active(now_ms);
        let observed_session = self.presence.observed_session(now_ms);
        let privacy_silence = self.settings.privacy_silence;
        let state = (
            any_focused,
            active_recently,
            observed_session.clone(),
            privacy_silence,
        );
        let needs_keepalive = (any_focused && active_recently) || privacy_silence;
        let keepalive_due = needs_keepalive
            && self
                .last_presence_sync_ms
                .is_some_and(|last_sync| now_ms.saturating_sub(last_sync) >= PRESENCE_KEEPALIVE_MS);

        if self.last_synced_presence.as_ref() != Some(&state) || keepalive_due {
            self.last_synced_presence = Some(state);
            self.last_presence_sync_ms = Some(now_ms);
            effects.push(KernelEffect::SyncDesktopPresenceToDaemon {
                any_focused,
                active_recently,
                observed_session,
                privacy_silence,
            });
        }
    }

    fn maybe_emit_snapshot_and_badge(&mut self, effects: &mut Vec<KernelEffect>) {
        if !self.snapshot_dirty {
            return;
        }
        self.snapshot_dirty = false;
        self.revision += 1;
        let next = self.snapshot();
        let badge = next.counts.dock_badge;
        effects.push(KernelEffect::PublishSnapshot(next));
        if self.last_published_badge != Some(badge) {
            self.last_published_badge = Some(badge);
            effects.push(KernelEffect::SetBadgeAndTray { count: badge });
        }
    }

    pub fn next_wake_ms(&self, now_ms: u64) -> Option<u64> {
        let item_wake = self
            .items
            .values()
            .filter_map(|item| match item.status {
                AttentionStatus::PendingSettle { fires_at_ms } => Some(fires_at_ms),
                AttentionStatus::Snoozed { until_ms } => Some(until_ms),
                _ => None,
            })
            .min();
        let away_wake = self.presence.next_away_deadline_ms(now_ms);
        let keepalive_wake = if (self.presence.any_focused()
            && self.presence.is_desktop_active(now_ms))
            || self.settings.privacy_silence
        {
            self.last_presence_sync_ms
                .map(|last_sync| last_sync.saturating_add(PRESENCE_KEEPALIVE_MS))
        } else {
            None
        };
        [item_wake, away_wake, keepalive_wake]
            .into_iter()
            .flatten()
            .min()
    }

    fn maybe_emit_next_timer(&mut self, now_ms: u64, effects: &mut Vec<KernelEffect>) {
        if let Some(wake) = self.next_wake_ms(now_ms) {
            if self.last_scheduled_wake != Some(wake) {
                self.last_scheduled_wake = Some(wake);
                effects.push(KernelEffect::ScheduleTimer { wake_at_ms: wake });
            }
        } else {
            self.last_scheduled_wake = None;
        }
    }

    fn push_diag(
        &mut self,
        timestamp_ms: u64,
        kind: &str,
        key: Option<AttentionKey>,
        outcome: &str,
        detail: Option<String>,
    ) {
        self.diagnostics.push_event(DiagnosticEvent {
            timestamp_ms,
            kind: kind.to_string(),
            key,
            outcome: outcome.to_string(),
            detail,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arbitrator::{
        arbitrate_mobile_delivery, CaptureGuard, DesktopPresenceSummary, MobileDevicePresence,
        MobilePushPrefs, SuppressReason,
    };
    use proptest::prelude::*;

    fn sess(id: &str) -> AttentionKey {
        AttentionKey::Session {
            host_id: "local".to_string(),
            backend_session_id: id.to_string(),
        }
    }

    fn sess_target(id: &str) -> NavigationTarget {
        NavigationTarget::Session {
            host_id: "local".to_string(),
            backend_session_id: id.to_string(),
            workspace_hint: Some("ws-1".to_string()),
        }
    }

    #[test]
    fn a_moved_item_replaces_an_older_one_and_yields_to_a_newer_one() {
        let owner = || AttentionKey::Session {
            host_id: "omarchy".into(),
            backend_session_id: "owner-1".into(),
        };
        let question = |key: AttentionKey, episode_id: &str| AttentionInput::SessionState {
            key,
            episode_id: Some(episode_id.into()),
            kind: Some(AttentionKind::Question),
            title: "Claude needs input".into(),
            body: "ws-1".into(),
            workspace_label: None,
            worktree_label: None,
            agent_label: None,
            target: Some(sess_target("proxy")),
            prompt_action: None,
            turn_duration_ms: None,
            suppressed: false,
            initial_triage: None,
        };
        let bell = |key: AttentionKey| AttentionInput::TerminalBell {
            key,
            title: "Terminal needs attention".into(),
            body: "ws-1".into(),
            workspace_label: None,
            worktree_label: None,
            target: None,
        };
        let moved = |seen_at_ms| AttentionInput::MoveItem {
            from: sess("proxy"),
            to: owner(),
            seen_at_ms,
        };
        let settings = NotificationSettings {
            terminal_bell: true,
            ..Default::default()
        };
        let new_kernel = || AttentionKernel::new(settings.clone());

        // Nothing there: the item, its banner and its click target change over, without a sound.
        let mut kernel = new_kernel();
        kernel.apply(question(sess("proxy"), "ep-1"), 100);
        let effects = kernel.apply(moved(None), 200);
        assert_eq!(kernel.items.keys().collect::<Vec<_>>(), [&owner()]);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            KernelEffect::WithdrawDesktopBanner { key } if *key == sess("proxy")
        )));
        assert!(effects.iter().any(|effect| matches!(
            effect,
            KernelEffect::ShowDesktopBanner { key, content, sound: false, .. }
                if *key == owner()
                    && matches!(
                        &content.target,
                        Some(NavigationTarget::Session { host_id, backend_session_id, .. })
                            if host_id == "omarchy" && backend_session_id == "owner-1"
                    )
        )));

        // The user has looked at the pane since the alert.
        let mut seen = new_kernel();
        seen.apply(question(sess("proxy"), "ep-1"), 100);
        let effects = seen.apply(moved(Some(150)), 200);
        assert_eq!(seen.items[&owner()].status, AttentionStatus::Acknowledged);
        assert!(!effects
            .iter()
            .any(|effect| matches!(effect, KernelEffect::ShowDesktopBanner { .. })));

        // Which of two items stays: (what the owner's key holds, when, what moves, what is left).
        let cases = [
            (question(owner(), "ep-1"), 50, "ep-2", "ep-2"),
            (question(owner(), "ep-3"), 150, "ep-2", "ep-3"),
            (bell(owner()), 150, "ep-2", "ep-2"),
        ];
        for (held, held_at_ms, moves, left) in cases {
            let mut kernel = new_kernel();
            kernel.apply(question(sess("proxy"), moves), 100);
            kernel.apply(held, held_at_ms);
            kernel.apply(moved(None), 200);
            assert_eq!(kernel.items.len(), 1);
            assert_eq!(kernel.items[&owner()].episode_id.as_deref(), Some(left));
        }
    }

    #[test]
    fn unfocused_active_pane_completes_never_auto_acked() {
        let mut kernel = AttentionKernel::default();
        // Window is focused on "local:s1", then blurs.
        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "main".into(),
                focused: true,
            },
            100,
        );
        kernel.apply(
            AttentionInput::Observe {
                window_label: "main".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s1".into()),
                interacted_at_ms: Some(100),
            },
            100,
        );
        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "main".into(),
                focused: false,
            },
            200,
        );

        let effects = kernel.apply(
            AttentionInput::SessionState {
                key: sess("s1"),
                episode_id: Some("ep-1".into()),
                kind: Some(AttentionKind::Completed),
                title: "Claude finished".into(),
                body: "ws-1".into(),
                workspace_label: Some("ws-1".into()),
                worktree_label: None,
                agent_label: Some("Claude".into()),
                target: Some(sess_target("s1")),
                prompt_action: None,
                turn_duration_ms: Some(12_000),
                suppressed: false,
                initial_triage: None,
            },
            300,
        );
        assert!(effects
            .iter()
            .any(|e| matches!(e, KernelEffect::ScheduleTimer { wake_at_ms: 2300 })));
        assert_eq!(kernel.compute_counts().dock_badge, 0);

        let tick_effects = kernel.apply(AttentionInput::Tick, 2300);
        assert!(tick_effects
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { .. })));
        assert!(tick_effects
            .iter()
            .any(|e| matches!(e, KernelEffect::SetBadgeAndTray { count: 1 })));
        assert_eq!(
            kernel.items.get(&sess("s1")).unwrap().status,
            AttentionStatus::Active
        );
    }

    #[test]
    fn settle_cancelled_when_working_resumes_before_deadline() {
        let mut kernel = AttentionKernel::default();
        kernel.apply(
            AttentionInput::SessionState {
                key: sess("s1"),
                episode_id: Some("ep-1".into()),
                kind: Some(AttentionKind::Completed),
                title: "Claude finished".into(),
                body: "ws-1".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_000,
        );
        let clear = kernel.apply(
            AttentionInput::SessionState {
                key: sess("s1"),
                episode_id: None,
                kind: None,
                title: String::new(),
                body: String::new(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_500,
        );
        assert!(!clear
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { .. })));
        assert!(kernel.items.is_empty());
        assert_eq!(kernel.compute_counts().dock_badge, 0);
        let tick = kernel.apply(AttentionInput::Tick, 3_500);
        assert!(!tick
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { .. })));
    }

    #[test]
    fn bell_off_never_silences_agent_completion() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = false;
        let mut kernel = AttentionKernel::new(settings);

        let bell_effects = kernel.apply(
            AttentionInput::TerminalBell {
                key: sess("s1"),
                title: "Bell".into(),
                body: "Terminal bell".into(),
                workspace_label: None,
                worktree_label: None,
                target: None,
            },
            1_000,
        );
        assert!(bell_effects.is_empty());

        kernel.apply(
            AttentionInput::SessionState {
                key: sess("s1"),
                episode_id: Some("ep-2".into()),
                kind: Some(AttentionKind::Completed),
                title: "Claude finished".into(),
                body: "Done".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_150,
        );
        let tick = kernel.apply(AttentionInput::Tick, 3_150);
        assert!(tick
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { sound: true, .. })));
    }

    #[test]
    fn bell_on_coalesces_silently_into_agent_upgrade() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        let mut kernel = AttentionKernel::new(settings);

        let bell = kernel.apply(
            AttentionInput::TerminalBell {
                key: sess("s1"),
                title: "Bell".into(),
                body: "Terminal bell".into(),
                workspace_label: None,
                worktree_label: None,
                target: None,
            },
            1_000,
        );
        assert!(bell
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { sound: true, .. })));

        let upgrade = kernel.apply(
            AttentionInput::SessionState {
                key: sess("s1"),
                episode_id: Some("ep-3".into()),
                kind: Some(AttentionKind::Approval),
                title: "Claude needs input".into(),
                body: "Approve tool?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_200,
        );
        assert!(upgrade
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { sound: false, .. })));
    }

    #[test]
    fn window_focus_switch_out_of_order_stays_focused() {
        let mut kernel = AttentionKernel::default();
        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "win-a".into(),
                focused: true,
            },
            1_000,
        );
        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "win-b".into(),
                focused: true,
            },
            1_100,
        );
        // Late blur from win-a arrives after win-b gained focus.
        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "win-a".into(),
                focused: false,
            },
            1_200,
        );
        assert!(kernel.presence.is_desktop_active(1_200));
        assert!(kernel.presence.any_focused());
    }

    #[test]
    fn mail_badge_respects_include_mail_in_dock_badge_setting() {
        let mut kernel = AttentionKernel::default();
        let mail_key = AttentionKey::Mail {
            account_id: "acc-1".into(),
            email_id: "msg-1".into(),
        };
        kernel.apply(
            AttentionInput::LocalSubmit {
                key: mail_key.clone(),
                kind: AttentionKind::Mail,
                title: "Alice".into(),
                body: "Hello".into(),
                episode_id: None,
                target: None,
            },
            1_000,
        );
        let counts_off = kernel.compute_counts();
        assert_eq!(counts_off.mail_badge, 1);
        assert_eq!(counts_off.dock_badge, 0);

        let mut next = kernel.settings.clone();
        next.include_mail_in_dock_badge = true;
        kernel.apply(AttentionInput::UpdateSettings(next), 1_100);
        assert_eq!(kernel.compute_counts().dock_badge, 1);

        // BrowserApproval always counts in dock_badge regardless of mail toggle.
        kernel.apply(
            AttentionInput::LocalSubmit {
                key: AttentionKey::BrowserApproval {
                    approval_id: "ba-1".into(),
                },
                kind: AttentionKind::Approval,
                title: "Browser approval".into(),
                body: "Allow origin".into(),
                episode_id: None,
                target: None,
            },
            1_200,
        );
        assert_eq!(kernel.compute_counts().dock_badge, 2);
    }

    #[test]
    fn ack_withdraws_banner_and_emits_mobile_clear() {
        let mut kernel = AttentionKernel::default();
        let k = sess("s1");
        kernel.apply(
            AttentionInput::SessionState {
                key: k.clone(),
                episode_id: Some("ep-9".into()),
                kind: Some(AttentionKind::Question),
                title: "Question".into(),
                body: "Pick option".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: Some(sess_target("s1")),
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_000,
        );
        kernel.record_mobile_push_delivered(&k.stable_id(), "dev-phone-1");

        let ack_effects = kernel.apply(
            AttentionInput::Action(AttentionAction::Acknowledge { key: k.clone() }),
            1_500,
        );
        assert!(ack_effects
            .iter()
            .any(|e| matches!(e, KernelEffect::WithdrawDesktopBanner { key } if key == &k)));
        assert!(ack_effects.iter().any(|e| matches!(
            e,
            KernelEffect::EmitMobileClear { device_id, .. } if device_id == "dev-phone-1"
        )));
        assert!(!kernel.items.get(&k).unwrap().banner_shown);
        assert_eq!(kernel.compute_counts().dock_badge, 0);
    }

    #[test]
    fn chatty_tracker_triggers_at_threshold_within_window() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        let mut kernel = AttentionKernel::new(settings);
        for i in 0..10u64 {
            kernel.apply(
                AttentionInput::TerminalBell {
                    key: sess("chatty-1"),
                    title: "Bell".into(),
                    body: "Ping".into(),
                    workspace_label: None,
                    worktree_label: None,
                    target: None,
                },
                1_000 + i * 1_100,
            );
        }
        let snap = kernel.snapshot();
        let prompt = snap.chatty_prompt.expect("chatty prompt at 10 bells");
        assert_eq!(prompt.session_ref, "local:chatty-1");
        assert_eq!(prompt.count, 10);
        assert!(!prompt.muted);
    }

    #[test]
    fn snooze_expires_and_reactivates_item() {
        let mut kernel = AttentionKernel::default();
        let k = sess("s-snooze");
        kernel.apply(
            AttentionInput::SessionState {
                key: k.clone(),
                episode_id: Some("ep-s".into()),
                kind: Some(AttentionKind::Approval),
                title: "Approval".into(),
                body: "Run?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_000,
        );
        kernel.apply(
            AttentionInput::Action(AttentionAction::Snooze {
                key: k.clone(),
                until_ms: 5_000,
            }),
            1_500,
        );
        assert_eq!(kernel.compute_counts().dock_badge, 0);
        let wake = kernel.apply(AttentionInput::Tick, 5_000);
        assert!(wake
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { key, .. } if key == &k)));
        assert_eq!(kernel.compute_counts().dock_badge, 1);
    }

    #[test]
    fn capture_guard_suppresses_all_mobile_push_kinds() {
        let device = MobileDevicePresence {
            device_id: "ios-1".into(),
            foreground: false,
            capture_guard: CaptureGuard {
                screen_captured: false,
                privacy_silence: false,
            },
            last_report_ms: 1_000,
        };
        let prefs = MobilePushPrefs {
            needs_input: true,
            finished_mode: crate::model::FinishedMode::EveryTurn,
            error_enabled: true,
            loudness: Default::default(),
        };
        for kind in [
            PushKind::Decision,
            PushKind::Finished,
            PushKind::Error,
            PushKind::GoalReport,
            PushKind::ChatReply,
        ] {
            let cap = arbitrate_mobile_delivery(
                kind,
                false,
                false,
                CaptureGuard {
                    screen_captured: true,
                    privacy_silence: false,
                },
                &device,
                DesktopPresenceSummary::default(),
                &prefs,
                Some(90_000),
            );
            assert_eq!(
                cap,
                MobileDeliveryDecision::Suppress {
                    reason: SuppressReason::ScreenCaptured
                }
            );
            let priv_sil = arbitrate_mobile_delivery(
                kind,
                false,
                false,
                CaptureGuard {
                    screen_captured: false,
                    privacy_silence: true,
                },
                &device,
                DesktopPresenceSummary::default(),
                &prefs,
                Some(90_000),
            );
            assert_eq!(
                priv_sil,
                MobileDeliveryDecision::Suppress {
                    reason: SuppressReason::PrivacySilence
                }
            );
        }
    }

    proptest! {
        #[test]
        fn prop_unfocused_never_auto_acks_and_badge_matches_active_items(
            bell_enabled in any::<bool>(),
            include_mail in any::<bool>(),
            events in prop::collection::vec(0u8..5, 1..25),
        ) {
            let mut settings = NotificationSettings::default();
            settings.terminal_bell = bell_enabled;
            settings.include_mail_in_dock_badge = include_mail;
            let mut kernel = AttentionKernel::new(settings);
            let mut now = 1_000u64;

            for op in events {
                now += 400;
                match op {
                    0 => {
                        kernel.apply(AttentionInput::TerminalBell {
                            key: sess("s1"),
                            title: "Bell".into(),
                            body: "B".into(),
                            workspace_label: None,
                            worktree_label: None,
                            target: None,
                        }, now);
                    }
                    1 => {
                        kernel.apply(AttentionInput::SessionState {
                            key: sess("s1"),
                            episode_id: Some(format!("ep-{now}")),
                            kind: Some(AttentionKind::Completed),
                            title: "Done".into(),
                            body: "D".into(),
                            workspace_label: None,
                            worktree_label: None,
                            agent_label: None,
                            target: None,
                            prompt_action: None,
                            turn_duration_ms: Some(5000),
                            suppressed: false,
                            initial_triage: None,
                        }, now);
                    }
                    2 => {
                        kernel.apply(AttentionInput::LocalSubmit {
                            key: AttentionKey::Mail {
                                account_id: "a".into(),
                                email_id: format!("m-{now}"),
                            },
                            kind: AttentionKind::Mail,
                            title: "Mail".into(),
                            body: "M".into(),
                            episode_id: None,
                            target: None,
                        }, now);
                    }
                    3 => {
                        kernel.apply(AttentionInput::Tick, now + 2_000);
                    }
                    _ => {
                        // Observe while unfocused must NEVER auto-acknowledge.
                        kernel.apply(AttentionInput::Observe {
                            window_label: "main".into(),
                            activity_mode: "worktrees".into(),
                            active_session_ref: Some("local:s1".into()),
                            interacted_at_ms: Some(now),
                        }, now);
                        if let Some(item) = kernel.items.get(&sess("s1")) {
                            prop_assert_ne!(&item.status, &AttentionStatus::Acknowledged);
                        }
                    }
                }
                let snap = kernel.snapshot();
                let expected_mail = if include_mail { snap.counts.mail_badge } else { 0 };
                prop_assert_eq!(snap.counts.dock_badge, snap.counts.worktrees_badge + expected_mail);
                prop_assert_eq!(snap.counts.tray_count, snap.counts.dock_badge);
            }
        }
    }

    #[test]
    fn session_state_redelivery_preserves_snoozed_and_settled() {
        let mut kernel = AttentionKernel::default();
        let k = sess("s-triage");
        kernel.apply(
            AttentionInput::SessionState {
                key: k.clone(),
                episode_id: Some("ep-t1".into()),
                kind: Some(AttentionKind::Approval),
                title: "Approve".into(),
                body: "Run?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: Some(sess_target("s-t1")),
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_000,
        );
        // Snooze the item, then re-deliver the exact same (kind, episode_id) frame.
        kernel.apply(
            AttentionInput::Action(AttentionAction::Snooze {
                key: k.clone(),
                until_ms: 10_000,
            }),
            1_200,
        );
        let redeliver_snoozed = kernel.apply(
            AttentionInput::SessionState {
                key: k.clone(),
                episode_id: Some("ep-t1".into()),
                kind: Some(AttentionKind::Approval),
                title: "Approve".into(),
                body: "Run?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: Some(sess_target("s-t1")),
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_500,
        );
        assert!(redeliver_snoozed.is_empty());
        assert_eq!(
            kernel.items.get(&k).unwrap().status,
            AttentionStatus::Snoozed { until_ms: 10_000 }
        );
        assert_eq!(kernel.compute_counts().dock_badge, 0);

        // Settle the item, then re-deliver the exact same (kind, episode_id) frame.
        kernel.apply(
            AttentionInput::Action(AttentionAction::Settle { key: k.clone() }),
            2_000,
        );
        let redeliver_settled = kernel.apply(
            AttentionInput::SessionState {
                key: k.clone(),
                episode_id: Some("ep-t1".into()),
                kind: Some(AttentionKind::Approval),
                title: "Approve".into(),
                body: "Run?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: Some(sess_target("s-t1")),
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            2_500,
        );
        assert!(redeliver_settled.is_empty());
        assert_eq!(
            kernel.items.get(&k).unwrap().status,
            AttentionStatus::Settled
        );
    }

    #[test]
    fn mute_and_unmute_updates_chatty_prompt_muted_flag() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        let mut kernel = AttentionKernel::new(settings);
        for i in 0..10u64 {
            kernel.apply(
                AttentionInput::TerminalBell {
                    key: sess("chatty-unmute"),
                    title: "Bell".into(),
                    body: "Ping".into(),
                    workspace_label: None,
                    worktree_label: None,
                    target: None,
                },
                1_000 + i * 1_100,
            );
        }
        assert!(!kernel.snapshot().chatty_prompt.unwrap().muted);

        kernel.apply(
            AttentionInput::Action(AttentionAction::MuteSession {
                session_ref: "local:chatty-unmute".into(),
                muted: true,
            }),
            20_000,
        );
        assert!(kernel.snapshot().chatty_prompt.unwrap().muted);

        kernel.apply(
            AttentionInput::Action(AttentionAction::MuteSession {
                session_ref: "local:chatty-unmute".into(),
                muted: false,
            }),
            21_000,
        );
        assert!(!kernel.snapshot().chatty_prompt.unwrap().muted);
    }

    #[test]
    fn banner_shown_true_to_false_withdraws_and_episode_counts_stay_bounded() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings.agent_task_complete = true;
        let mut kernel = AttentionKernel::new(settings);

        let k = sess("s-bell-withdraw");
        // 1. Bell shows banner.
        kernel.apply(
            AttentionInput::TerminalBell {
                key: k.clone(),
                title: "Bell".into(),
                body: "Ring".into(),
                workspace_label: None,
                worktree_label: None,
                target: None,
            },
            1_000,
        );
        assert!(kernel.items.get(&k).unwrap().banner_shown);

        // 2. Turn agent_task_complete off, then upgrade within coalesce window -> must withdraw Bell banner.
        let mut next_settings = kernel.settings.clone();
        next_settings.agent_task_complete = false;
        kernel.apply(AttentionInput::UpdateSettings(next_settings), 1_100);
        let upgrade_off = kernel.apply(
            AttentionInput::SessionState {
                key: k.clone(),
                episode_id: Some("ep-off".into()),
                kind: Some(AttentionKind::Completed),
                title: "Done".into(),
                body: "Done".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_200,
        );
        assert!(upgrade_off
            .iter()
            .any(|e| matches!(e, KernelEffect::WithdrawDesktopBanner { key } if key == &k)));
        assert!(!kernel.items.get(&k).unwrap().banner_shown);

        // 3. Bell -> Agent upgrade when enabled increments episode_alert_counts.
        let mut enabled_settings = kernel.settings.clone();
        enabled_settings.agent_task_complete = true;
        kernel.apply(AttentionInput::UpdateSettings(enabled_settings), 2_000);
        let k2 = sess("s-bell-count");
        kernel.apply(
            AttentionInput::TerminalBell {
                key: k2.clone(),
                title: "Bell".into(),
                body: "Ring".into(),
                workspace_label: None,
                worktree_label: None,
                target: None,
            },
            3_000,
        );
        kernel.apply(
            AttentionInput::SessionState {
                key: k2.clone(),
                episode_id: Some("ep-coal".into()),
                kind: Some(AttentionKind::Approval),
                title: "Approve".into(),
                body: "Run?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            3_200,
        );
        assert_eq!(kernel.alerts_for_episode(&k2, "ep-coal"), 1);

        // 4. LocalSubmit observed after earlier banner_shown == true withdraws banner.
        let mail_key = AttentionKey::Mail {
            account_id: "acc-1".into(),
            email_id: "m-obs".into(),
        };
        kernel.apply(
            AttentionInput::LocalSubmit {
                key: mail_key.clone(),
                kind: AttentionKind::Mail,
                title: "Mail".into(),
                body: "Body".into(),
                episode_id: Some("mail-1".into()),
                target: None,
            },
            4_000,
        );
        assert!(kernel.items.get(&mail_key).unwrap().banner_shown);
        // Focus mail mode, then submit new episode for same mail key -> observed withdraws banner.
        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "main".into(),
                focused: true,
            },
            4_100,
        );
        kernel.apply(
            AttentionInput::Observe {
                window_label: "main".into(),
                activity_mode: "mail".into(),
                active_session_ref: None,
                interacted_at_ms: None,
            },
            4_100,
        );
        let obs_effects = kernel.apply(
            AttentionInput::LocalSubmit {
                key: mail_key.clone(),
                kind: AttentionKind::Mail,
                title: "Mail".into(),
                body: "Reminder".into(),
                episode_id: Some("mail-2".into()),
                target: None,
            },
            4_200,
        );
        assert!(obs_effects
            .iter()
            .any(|e| matches!(e, KernelEffect::WithdrawDesktopBanner { key } if key == &mail_key)));
        assert!(!kernel.items.get(&mail_key).unwrap().banner_shown);

        // 5. episode_alert_counts stays bounded at EPISODE_ALERT_CAPACITY.
        for idx in 0..(EPISODE_ALERT_CAPACITY + 25) {
            kernel.record_episode_alert(&k2, &format!("ep-cap-{idx}"));
        }
        assert!(kernel.episode_alert_counts.len() <= EPISODE_ALERT_CAPACITY);
    }

    #[test]
    fn local_submit_dedupes_matching_episode_and_re_alerts_on_new_episode() {
        let mut kernel = AttentionKernel::default();
        let mail_key = AttentionKey::Mail {
            account_id: "acc-1".into(),
            email_id: "m-dedupe".into(),
        };
        let first = kernel.apply(
            AttentionInput::LocalSubmit {
                key: mail_key.clone(),
                kind: AttentionKind::Mail,
                title: "Alice".into(),
                body: "Initial".into(),
                episode_id: Some("ep-1".into()),
                target: None,
            },
            1_000,
        );
        assert!(first
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { .. })));

        // Re-submit same (key, kind, episode_id) -> strictly deduplicated.
        let dup = kernel.apply(
            AttentionInput::LocalSubmit {
                key: mail_key.clone(),
                kind: AttentionKind::Mail,
                title: "Alice".into(),
                body: "Initial".into(),
                episode_id: Some("ep-1".into()),
                target: None,
            },
            1_100,
        );
        assert!(dup.is_empty());

        // Acknowledge, then re-submit same episode_id -> still deduplicated.
        kernel.apply(
            AttentionInput::Action(AttentionAction::Acknowledge {
                key: mail_key.clone(),
            }),
            1_200,
        );
        let dup_after_ack = kernel.apply(
            AttentionInput::LocalSubmit {
                key: mail_key.clone(),
                kind: AttentionKind::Mail,
                title: "Alice".into(),
                body: "Initial".into(),
                episode_id: Some("ep-1".into()),
                target: None,
            },
            1_300,
        );
        assert!(dup_after_ack.is_empty());

        // New episode_id (e.g. reminder/snooze trigger) replaces Acknowledged and re-alerts.
        let reminder = kernel.apply(
            AttentionInput::LocalSubmit {
                key: mail_key.clone(),
                kind: AttentionKind::Mail,
                title: "Alice".into(),
                body: "Reminder".into(),
                episode_id: Some("ep-reminder-2".into()),
                target: None,
            },
            2_000,
        );
        assert!(reminder
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { .. })));
        assert_eq!(
            kernel.items.get(&mail_key).unwrap().status,
            AttentionStatus::Active
        );
    }

    fn exited(id: &str) -> AttentionInput {
        AttentionInput::SessionExited {
            key: sess(id),
            title: "Terminal session ended".into(),
            body: "exit code 1".into(),
            workspace_label: None,
            agent_label: None,
            target: Some(sess_target(id)),
        }
    }

    fn banners(effects: &[KernelEffect]) -> usize {
        effects
            .iter()
            .filter(|effect| matches!(effect, KernelEffect::ShowDesktopBanner { .. }))
            .count()
    }

    fn command_finished(id: &str) -> AttentionInput {
        AttentionInput::CommandFinished {
            key: sess(id),
            title: "Command finished".into(),
            body: "make · 2m 5s".into(),
            workspace_label: Some("ws".into()),
            target: Some(sess_target(id)),
        }
    }

    fn bell(id: &str) -> AttentionInput {
        AttentionInput::TerminalBell {
            key: sess(id),
            title: "Bell".into(),
            body: "Ring".into(),
            workspace_label: None,
            worktree_label: None,
            target: None,
        }
    }

    #[test]
    fn a_finished_command_alerts_only_when_enabled_and_not_watched() {
        // On by default, and independent of the bell setting.
        let mut kernel = AttentionKernel::new(NotificationSettings::default());
        assert_eq!(banners(&kernel.apply(command_finished("s1"), 1_000)), 1);
        let item = &kernel.items[&sess("s1")];
        assert_eq!(item.body, "make · 2m 5s");
        assert_eq!(item.workspace_label.as_deref(), Some("ws"));
        assert_eq!(kernel.compute_counts().dock_badge, 1);

        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "main".into(),
                focused: true,
            },
            4_900,
        );
        kernel.apply(
            AttentionInput::Observe {
                window_label: "main".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s2".into()),
                interacted_at_ms: Some(4_950),
            },
            4_950,
        );
        assert_eq!(banners(&kernel.apply(command_finished("s2"), 5_000)), 0);
        assert_eq!(banners(&kernel.apply(command_finished("s3"), 5_000)), 1);

        let mut settings = NotificationSettings::default();
        settings.notify_on_finish = false;
        let mut kernel = AttentionKernel::new(settings);
        assert_eq!(banners(&kernel.apply(command_finished("s1"), 1_000)), 0);
        assert!(kernel.items.is_empty());
    }

    #[test]
    fn a_finished_command_and_a_bell_or_osc_around_it_share_one_banner() {
        let osc = |id: &str| AttentionInput::OscNotification {
            key: sess(id),
            title: "Build".into(),
            body: "Done".into(),
            target: None,
        };
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        for other in [bell("s1"), osc("s1")] {
            for (first, second) in [
                (command_finished("s1"), other.clone()),
                (other.clone(), command_finished("s1")),
            ] {
                let mut kernel = AttentionKernel::new(settings.clone());
                assert_eq!(banners(&kernel.apply(first, 1_000)), 1);
                assert_eq!(banners(&kernel.apply(second.clone(), 1_100)), 0);
                assert_eq!(
                    banners(&kernel.apply(second, 1_000 + BELL_COALESCE_WINDOW_MS)),
                    1,
                    "a later alert is a new one"
                );
            }
        }
    }

    #[test]
    fn a_background_session_death_alerts_once_and_outlives_what_the_session_says_later() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings.osc_notifications = true;
        let mut kernel = AttentionKernel::new(settings);
        let key = sess("s1");

        assert_eq!(banners(&kernel.apply(exited("s1"), 1_000)), 1);
        let dead = kernel.items[&key].clone();
        assert_eq!(dead.kind, AttentionKind::SessionDied);
        assert_eq!(dead.status, AttentionStatus::Active);
        assert_eq!(kernel.snapshot().center, vec![dead.clone()]);
        assert_eq!(kernel.compute_counts().dock_badge, 1);
        assert_eq!(kernel.compute_counts().supervisor_needs_you, 0);

        let late = [
            exited("s1"),
            AttentionInput::TerminalBell {
                key: key.clone(),
                title: "Bell".into(),
                body: "Ring".into(),
                workspace_label: None,
                worktree_label: None,
                target: None,
            },
            AttentionInput::OscNotification {
                key: key.clone(),
                title: "Osc".into(),
                body: "Late".into(),
                target: None,
            },
            AttentionInput::SessionState {
                key: key.clone(),
                episode_id: None,
                kind: None,
                title: String::new(),
                body: String::new(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
        ];
        for (at, input) in (5_000..).step_by(1_000).zip(late) {
            assert_eq!(banners(&kernel.apply(input, at)), 0);
            assert_eq!(kernel.items[&key], dead);
        }

        let closed = kernel.apply(AttentionInput::RemoveItem { key: key.clone() }, 20_000);
        assert!(closed.contains(&KernelEffect::WithdrawDesktopBanner { key: key.clone() }));
        assert!(!kernel.items.contains_key(&key));
    }

    #[test]
    fn a_session_death_respects_the_suppress_rules() {
        let watched = |kernel: &mut AttentionKernel| {
            kernel.apply(
                AttentionInput::WindowFocus {
                    window_label: "main".into(),
                    focused: true,
                },
                900,
            );
            kernel.apply(
                AttentionInput::Observe {
                    window_label: "main".into(),
                    activity_mode: "worktrees".into(),
                    active_session_ref: Some("local:s1".into()),
                    interacted_at_ms: Some(950),
                },
                950,
            );
        };
        let muted = |kernel: &mut AttentionKernel| {
            kernel.apply(
                AttentionInput::Action(AttentionAction::MuteSession {
                    session_ref: "local:s1".into(),
                    muted: true,
                }),
                900,
            );
        };
        let silenced = |kernel: &mut AttentionKernel| kernel.settings.privacy_silence = true;
        let disabled = |kernel: &mut AttentionKernel| kernel.settings.enabled = false;
        let cases: [(&str, &dyn Fn(&mut AttentionKernel), AttentionStatus); 4] = [
            ("watched", &watched, AttentionStatus::Acknowledged),
            ("muted", &muted, AttentionStatus::Active),
            ("privacy silence", &silenced, AttentionStatus::Active),
            ("notifications off", &disabled, AttentionStatus::Active),
        ];
        for (name, prepare, status) in cases {
            let mut kernel = AttentionKernel::default();
            prepare(&mut kernel);
            assert_eq!(banners(&kernel.apply(exited("s1"), 1_000)), 0, "{name}");
            assert_eq!(kernel.items[&sess("s1")].status, status, "{name}");
        }
    }

    #[test]
    fn a_session_death_replaces_the_request_it_leaves_unanswerable() {
        let mut kernel = AttentionKernel::default();
        kernel.apply(
            AttentionInput::SessionState {
                key: sess("s1"),
                episode_id: Some("ep-1".into()),
                kind: Some(AttentionKind::Approval),
                title: "Claude needs input".into(),
                body: "Approve?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_000,
        );
        assert_eq!(banners(&kernel.apply(exited("s1"), 2_000)), 1);
        let snapshot = kernel.snapshot();
        assert!(snapshot.stage.is_empty());
        assert_eq!(snapshot.center.len(), 1);
        assert_eq!(kernel.active_banner_count(), 1);
    }

    #[test]
    fn trace_export_attention_lifecycle() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = false;
        settings.include_mail_in_dock_badge = false;
        let mut kernel = AttentionKernel::new(settings);

        let mut events: Vec<KernelTraceEvent> = Vec::new();
        let mut step = 0usize;
        #[allow(clippy::too_many_arguments)]
        let mut push_step = |ev: &str,
                             now_ms: u64,
                             key: Option<&AttentionKey>,
                             win: Option<&str>,
                             ep: Option<&str>,
                             pk: Option<PushKind>,
                             k: &AttentionKernel,
                             effects: &[KernelEffect],
                             observed: bool,
                             focused: bool,
                             screen_captured: bool,
                             privacy_silence: bool,
                             push_emitted: bool| {
            step += 1;
            let mut emitted_banners = 0usize;
            let mut withdrawn_banners = 0usize;
            let mut emitted_sound = false;
            for eff in effects {
                match eff {
                    KernelEffect::ShowDesktopBanner { sound, .. } => {
                        emitted_banners += 1;
                        if *sound {
                            emitted_sound = true;
                        }
                    }
                    KernelEffect::WithdrawDesktopBanner { .. } => {
                        withdrawn_banners += 1;
                    }
                    _ => {}
                }
            }
            let active_count = k
                .items
                .values()
                .filter(|item| item.status.is_active())
                .count();
            let (session_status, session_banner_shown) = match key.and_then(|ak| k.items.get(ak)) {
                Some(item) => {
                    let st = match item.status {
                        AttentionStatus::PendingSettle { .. } => "pending",
                        AttentionStatus::Active => "active",
                        AttentionStatus::Acknowledged => "acked",
                        AttentionStatus::Snoozed { .. } => "snoozed",
                        AttentionStatus::Settled => "settled",
                    };
                    (Some(st.to_string()), item.banner_shown)
                }
                None => (Some("none".to_string()), false),
            };
            events.push(KernelTraceEvent {
                step,
                event: ev.to_string(),
                now_ms,
                key: key.map(AttentionKey::stable_id),
                window: win.map(str::to_string),
                episode_id: ep.map(str::to_string),
                push_kind: pk,
                bell_enabled: k.settings.terminal_bell,
                include_mail: k.settings.include_mail_in_dock_badge,
                observed,
                focused,
                screen_captured,
                privacy_silence,
                emitted_banners,
                withdrawn_banners,
                emitted_sound,
                active_count,
                badge_count: k.compute_counts().dock_badge,
                session_status,
                session_banner_shown,
                push_emitted,
            });
        };

        let s1 = sess("s1");
        // Step 1: Window "main" focuses, then blurs.
        let eff1 = kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "main".into(),
                focused: true,
            },
            100,
        );
        push_step(
            "focus",
            100,
            None,
            Some("main"),
            None,
            None,
            &kernel,
            &eff1,
            false,
            true,
            false,
            false,
            false,
        );

        let eff2 = kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "main".into(),
                focused: false,
            },
            200,
        );
        push_step(
            "blur",
            200,
            None,
            Some("main"),
            None,
            None,
            &kernel,
            &eff2,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 3: Bell while bell_enabled == false (strict no-op).
        let eff3 = kernel.apply(
            AttentionInput::TerminalBell {
                key: s1.clone(),
                title: "Bell".into(),
                body: "Ring".into(),
                workspace_label: None,
                worktree_label: None,
                target: None,
            },
            300,
        );
        push_step(
            "bell",
            300,
            Some(&s1),
            None,
            None,
            None,
            &kernel,
            &eff3,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 4: Agent completion 150ms after disabled bell -> PendingSettle.
        let eff4 = kernel.apply(
            AttentionInput::SessionState {
                key: s1.clone(),
                episode_id: Some("ep-1".into()),
                kind: Some(AttentionKind::Completed),
                title: "Claude finished".into(),
                body: "Done".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: Some(70_000),
                suppressed: false,
                initial_triage: None,
            },
            450,
        );
        push_step(
            "agentCompleted",
            450,
            Some(&s1),
            None,
            Some("ep-1"),
            None,
            &kernel,
            &eff4,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 5: Observe while unfocused on a real pending item -> must NOT auto-ack.
        let eff5 = kernel.apply(
            AttentionInput::Observe {
                window_label: "main".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s1".into()),
                interacted_at_ms: Some(500),
            },
            500,
        );
        push_step(
            "observe",
            500,
            Some(&s1),
            Some("main"),
            Some("ep-1"),
            None,
            &kernel,
            &eff5,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 6: Settle tick fires banner + sound + badge 1.
        let eff6 = kernel.apply(AttentionInput::Tick, 2_450);
        push_step(
            "settleTick",
            2_450,
            Some(&s1),
            None,
            Some("ep-1"),
            None,
            &kernel,
            &eff6,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 7: Observe while unfocused on the now-active item -> still must NOT auto-ack.
        let eff7 = kernel.apply(
            AttentionInput::Observe {
                window_label: "main".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s1".into()),
                interacted_at_ms: Some(2_460),
            },
            2_460,
        );
        push_step(
            "observe",
            2_460,
            Some(&s1),
            Some("main"),
            Some("ep-1"),
            None,
            &kernel,
            &eff7,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 8: CaptureGuard suppresses mobile push across push kinds.
        let dev = MobileDevicePresence {
            device_id: "phone-1".into(),
            foreground: false,
            capture_guard: CaptureGuard::default(),
            last_report_ms: 2_450,
        };
        let decision = arbitrate_mobile_delivery(
            PushKind::ChatReply,
            false,
            false,
            CaptureGuard {
                screen_captured: true,
                privacy_silence: false,
            },
            &dev,
            DesktopPresenceSummary::default(),
            &MobilePushPrefs::default(),
            None,
        );
        let pushed = matches!(decision, MobileDeliveryDecision::EmitMobilePush { .. });
        push_step(
            "arbitratePush",
            2_500,
            Some(&s1),
            None,
            Some("ep-1"),
            Some(PushKind::ChatReply),
            &kernel,
            &[],
            false,
            false,
            true,
            false,
            pushed,
        );

        // Step 9: Mail arrival does not increment dock_badge when include_mail_in_dock_badge is false.
        let mail_key = AttentionKey::Mail {
            account_id: "acc-1".into(),
            email_id: "m-1".into(),
        };
        let eff9 = kernel.apply(
            AttentionInput::LocalSubmit {
                key: mail_key.clone(),
                kind: AttentionKind::Mail,
                title: "Mail".into(),
                body: "Hello".into(),
                episode_id: None,
                target: None,
            },
            2_600,
        );
        push_step(
            "mailSubmit",
            2_600,
            Some(&mail_key),
            None,
            None,
            None,
            &kernel,
            &eff9,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 10: Acknowledge s1 -> withdraws banner, dock_badge drops to 0.
        let eff10 = kernel.apply(
            AttentionInput::Action(AttentionAction::Acknowledge { key: s1.clone() }),
            2_700,
        );
        push_step(
            "ack",
            2_700,
            Some(&s1),
            None,
            Some("ep-1"),
            None,
            &kernel,
            &eff10,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 11: Resume working clears s1 back to idle before bell-coalesce & snooze steps.
        let eff11 = kernel.apply(
            AttentionInput::SessionState {
                key: s1.clone(),
                episode_id: None,
                kind: None,
                title: String::new(),
                body: String::new(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            2_800,
        );
        push_step(
            "resumeWorking",
            2_800,
            Some(&s1),
            None,
            None,
            None,
            &kernel,
            &eff11,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 12: Enable terminal_bell so bell-coalesce upgrade can be exercised.
        let mut bell_on = kernel.settings.clone();
        bell_on.terminal_bell = true;
        let eff12 = kernel.apply(AttentionInput::UpdateSettings(bell_on), 2_900);
        push_step(
            "settingsUpdate",
            2_900,
            Some(&s1),
            None,
            None,
            None,
            &kernel,
            &eff12,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 13: Bell fires while bell_enabled == true -> Active bell banner, badge 1.
        let eff13 = kernel.apply(
            AttentionInput::TerminalBell {
                key: s1.clone(),
                title: "Bell".into(),
                body: "Ring".into(),
                workspace_label: None,
                worktree_label: None,
                target: None,
            },
            4_500,
        );
        push_step(
            "bell",
            4_500,
            Some(&s1),
            None,
            None,
            None,
            &kernel,
            &eff13,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 14: AgentCompleted within BELL_COALESCE_WINDOW_MS upgrades Bell silently into
        // Active (skipping PendingSettle) and records 1 alert for ep-2.
        let eff14 = kernel.apply(
            AttentionInput::SessionState {
                key: s1.clone(),
                episode_id: Some("ep-2".into()),
                kind: Some(AttentionKind::Completed),
                title: "Claude finished".into(),
                body: "Done 2".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: Some(70_000),
                suppressed: false,
                initial_triage: None,
            },
            4_700,
        );
        push_step(
            "agentCompleted",
            4_700,
            Some(&s1),
            None,
            Some("ep-2"),
            None,
            &kernel,
            &eff14,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 15: Snooze s1 -> withdraws banner, drops dock_badge to 0.
        let eff15 = kernel.apply(
            AttentionInput::Action(AttentionAction::Snooze {
                key: s1.clone(),
                until_ms: 10_000,
            }),
            4_800,
        );
        push_step(
            "snooze",
            4_800,
            Some(&s1),
            None,
            Some("ep-2"),
            None,
            &kernel,
            &eff15,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 16: Snooze expires -> reactivates s1 without double-counting ep-2 initial alert.
        let eff16 = kernel.apply(AttentionInput::Tick, 10_000);
        push_step(
            "snoozeTick",
            10_000,
            Some(&s1),
            None,
            Some("ep-2"),
            None,
            &kernel,
            &eff16,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 17: Acknowledge s1 -> withdraws banner, dock_badge drops to 0.
        let eff17 = kernel.apply(
            AttentionInput::Action(AttentionAction::Acknowledge { key: s1.clone() }),
            10_100,
        );
        push_step(
            "ack",
            10_100,
            Some(&s1),
            None,
            Some("ep-2"),
            None,
            &kernel,
            &eff17,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 18: s1's process ends in the background -> banner, badge 1.
        let session_exited = AttentionInput::SessionExited {
            key: s1.clone(),
            title: "Terminal session ended".into(),
            body: "exit code 1".into(),
            workspace_label: None,
            agent_label: None,
            target: None,
        };
        let eff18 = kernel.apply(session_exited.clone(), 11_000);
        push_step(
            "sessionExited",
            11_000,
            Some(&s1),
            None,
            None,
            None,
            &kernel,
            &eff18,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 19: The same exit reported again changes nothing.
        let eff19 = kernel.apply(session_exited, 11_100);
        push_step(
            "sessionExited",
            11_100,
            Some(&s1),
            None,
            None,
            None,
            &kernel,
            &eff19,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 20: The agent's last completion arrives late and does not replace the death.
        let eff20 = kernel.apply(
            AttentionInput::SessionState {
                key: s1.clone(),
                episode_id: Some("ep-3".into()),
                kind: Some(AttentionKind::Completed),
                title: "Claude finished".into(),
                body: "Done 3".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            11_200,
        );
        push_step(
            "agentCompleted",
            11_200,
            Some(&s1),
            None,
            Some("ep-3"),
            None,
            &kernel,
            &eff20,
            false,
            false,
            false,
            false,
            false,
        );

        // Step 21: Acknowledge the death -> withdraws banner, dock_badge drops to 0.
        let eff21 = kernel.apply(
            AttentionInput::Action(AttentionAction::Acknowledge { key: s1.clone() }),
            11_300,
        );
        push_step(
            "ack",
            11_300,
            Some(&s1),
            None,
            None,
            None,
            &kernel,
            &eff21,
            false,
            false,
            false,
            false,
            false,
        );

        assert_eq!(kernel.compute_counts().dock_badge, 0);
        assert!(!kernel.items.get(&s1).unwrap().banner_shown);
        assert_eq!(kernel.active_banner_count(), 1);
        assert_eq!(kernel.alerts_for_episode(&s1, "ep-1"), 1);
        assert_eq!(kernel.alerts_for_episode(&s1, "ep-2"), 1);

        let Some(out_dir) = std::env::var_os("FERRYX_TRACE_OUT_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(out_dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write_ndjson = |name: &str, rows: &[KernelTraceEvent]| {
            let body: String = rows
                .iter()
                .map(|r| format!("{}\n", serde_json::to_string(r).unwrap()))
                .collect();
            std::fs::write(dir.join(name), body).unwrap();
        };

        write_ndjson("attention_lifecycle.valid.ndjson", &events);

        // Negative traces: mutate raw observed outputs so AttentionLifecycleTrace.tla catches each
        // violation directly via its stepped formal model invariants.
        let mut neg_dup = events.clone();
        neg_dup[5].emitted_banners = 2;
        write_ndjson(
            "attention_lifecycle.negative.NoDuplicateAlertPerEpisode.ndjson",
            &neg_dup,
        );

        let mut neg_bell = events.clone();
        neg_bell[5].emitted_banners = 0;
        neg_bell[5].emitted_sound = false;
        write_ndjson(
            "attention_lifecycle.negative.NoBellSilencingAgentWhenBellOff.ndjson",
            &neg_bell,
        );

        let mut neg_unfocused = events.clone();
        neg_unfocused[4].session_status = Some("acked".to_string());
        neg_unfocused[4].withdrawn_banners = 1;
        write_ndjson(
            "attention_lifecycle.negative.NoAutoAckWhenUnfocused.ndjson",
            &neg_unfocused,
        );

        let mut neg_stale = events.clone();
        neg_stale[9].session_banner_shown = true;
        neg_stale[9].withdrawn_banners = 0;
        write_ndjson(
            "attention_lifecycle.negative.NoStaleBannerAfterAck.ndjson",
            &neg_stale,
        );

        let mut neg_badge = events.clone();
        neg_badge[8].badge_count = 2;
        write_ndjson(
            "attention_lifecycle.negative.BadgeMatchesSnapshot.ndjson",
            &neg_badge,
        );

        let mut neg_guard = events.clone();
        neg_guard[7].push_emitted = true;
        write_ndjson(
            "attention_lifecycle.negative.CaptureGuardSuppressesAllPushKinds.ndjson",
            &neg_guard,
        );

        // A completion the kernel dropped leaves the badge at 0, as a pending one does.
        let mut neg_session = events.clone();
        neg_session[3].session_status = Some("none".to_string());
        write_ndjson(
            "attention_lifecycle.negative.SessionMatchesModel.ndjson",
            &neg_session,
        );

        // A death the kernel recorded without telling the user.
        let mut neg_death = events.clone();
        neg_death[17].session_banner_shown = false;
        neg_death[17].emitted_banners = 0;
        write_ndjson(
            "attention_lifecycle.negative.SessionDeathIsShown.ndjson",
            &neg_death,
        );
    }

    #[test]
    fn privacy_silence_suppresses_non_test_probe_and_withdraws_live_banners_on_enable() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings.osc_notifications = true;
        settings.custom_sound_id = "custom".into();
        settings.custom_sound_path = Some("/tmp/alert.wav".into());
        let mut kernel = AttentionKernel::new(settings);

        let s1 = sess("s-live");
        let mail = AttentionKey::Mail {
            account_id: "acc-1".into(),
            email_id: "m-live".into(),
        };
        let probe1 = AttentionKey::System {
            kind: SystemNoticeKind::TestProbe,
            id: "probe-1".into(),
        };

        // 1. Live banners before privacy_silence is enabled.
        kernel.apply(
            AttentionInput::SessionState {
                key: s1.clone(),
                episode_id: Some("ep-1".into()),
                kind: Some(AttentionKind::Approval),
                title: "Approve".into(),
                body: "Run?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_000,
        );
        kernel.apply(
            AttentionInput::LocalSubmit {
                key: mail.clone(),
                kind: AttentionKind::Mail,
                title: "Mail".into(),
                body: "Hi".into(),
                episode_id: Some("m-1".into()),
                target: None,
            },
            1_100,
        );
        kernel.apply(
            AttentionInput::LocalSubmit {
                key: probe1.clone(),
                kind: AttentionKind::System,
                title: "Probe".into(),
                body: "Test".into(),
                episode_id: None,
                target: None,
            },
            1_200,
        );
        assert!(kernel.items.get(&s1).unwrap().banner_shown);
        assert!(kernel.items.get(&mail).unwrap().banner_shown);
        assert!(kernel.items.get(&probe1).unwrap().banner_shown);

        // 2. Enabling privacy_silence withdraws every live non-TestProbe banner and syncs daemon.
        let mut silenced = kernel.settings.clone();
        silenced.privacy_silence = true;
        let toggle = kernel.apply(AttentionInput::UpdateSettings(silenced), 1_500);
        assert!(toggle
            .iter()
            .any(|e| matches!(e, KernelEffect::WithdrawDesktopBanner { key } if key == &s1)));
        assert!(toggle
            .iter()
            .any(|e| matches!(e, KernelEffect::WithdrawDesktopBanner { key } if key == &mail)));
        assert!(!toggle
            .iter()
            .any(|e| matches!(e, KernelEffect::WithdrawDesktopBanner { key } if key == &probe1)));
        assert!(toggle.iter().any(|e| matches!(
            e,
            KernelEffect::SyncDesktopPresenceToDaemon {
                privacy_silence: true,
                ..
            }
        )));
        assert!(!kernel.items.get(&s1).unwrap().banner_shown);
        assert!(!kernel.items.get(&mail).unwrap().banner_shown);
        assert!(kernel.items.get(&probe1).unwrap().banner_shown);

        // 3. While privacy_silence is on, non-TestProbe alerts never emit banners or sounds.
        let needs_you = kernel.apply(
            AttentionInput::SessionState {
                key: sess("s-needs"),
                episode_id: Some("ep-needs".into()),
                kind: Some(AttentionKind::Question),
                title: "Question".into(),
                body: "Pick?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            2_000,
        );
        assert!(!needs_you.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. } | KernelEffect::PlayCustomSound { .. }
        )));
        assert_eq!(
            kernel.diagnostics.events.back().unwrap().outcome,
            "suppressed: privacy_silence"
        );

        // Completed settle tick is also suppressed.
        kernel.apply(
            AttentionInput::SessionState {
                key: sess("s-done"),
                episode_id: Some("ep-done".into()),
                kind: Some(AttentionKind::Completed),
                title: "Done".into(),
                body: "Finished".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            2_100,
        );
        let settle_tick = kernel.apply(AttentionInput::Tick, 2_100 + DONE_SETTLE_MS);
        assert!(!settle_tick.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. } | KernelEffect::PlayCustomSound { .. }
        )));
        assert!(!kernel.items.get(&sess("s-done")).unwrap().banner_shown);
        assert_eq!(
            kernel.diagnostics.events.back().unwrap().outcome,
            "suppressed: privacy_silence"
        );

        // Bell, OSC, BrowserApproval, and Snooze expiry are all suppressed.
        let bell = kernel.apply(
            AttentionInput::TerminalBell {
                key: sess("s-bell"),
                title: "Bell".into(),
                body: "Ring".into(),
                workspace_label: None,
                worktree_label: None,
                target: None,
            },
            5_000,
        );
        assert!(!bell.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. } | KernelEffect::PlayCustomSound { .. }
        )));
        assert_eq!(
            kernel.diagnostics.events.back().unwrap().outcome,
            "suppressed: privacy_silence"
        );

        let osc = kernel.apply(
            AttentionInput::OscNotification {
                key: sess("s-osc"),
                title: "OSC".into(),
                body: "Ping".into(),
                target: None,
            },
            5_100,
        );
        assert!(!osc.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. } | KernelEffect::PlayCustomSound { .. }
        )));
        assert_eq!(
            kernel.diagnostics.events.back().unwrap().outcome,
            "suppressed: privacy_silence"
        );

        let approval = kernel.apply(
            AttentionInput::LocalSubmit {
                key: AttentionKey::BrowserApproval {
                    approval_id: "ba-silenced".into(),
                },
                kind: AttentionKind::Approval,
                title: "Browser".into(),
                body: "Allow".into(),
                episode_id: None,
                target: None,
            },
            5_200,
        );
        assert!(!approval.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. } | KernelEffect::PlayCustomSound { .. }
        )));
        assert_eq!(
            kernel.diagnostics.events.back().unwrap().outcome,
            "suppressed: privacy_silence"
        );

        kernel.apply(
            AttentionInput::Action(AttentionAction::Snooze {
                key: sess("s-needs"),
                until_ms: 6_000,
            }),
            5_300,
        );
        let snooze_wake = kernel.apply(AttentionInput::Tick, 6_000);
        assert!(!snooze_wake.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. } | KernelEffect::PlayCustomSound { .. }
        )));
        assert_eq!(
            kernel.diagnostics.events.back().unwrap().outcome,
            "suppressed: privacy_silence"
        );

        // 4. TestProbe STILL shows banner and plays custom sound while privacy_silence is on.
        let probe2 = kernel.apply(
            AttentionInput::LocalSubmit {
                key: AttentionKey::System {
                    kind: SystemNoticeKind::TestProbe,
                    id: "probe-2".into(),
                },
                kind: AttentionKind::System,
                title: "Test".into(),
                body: "Probe".into(),
                episode_id: None,
                target: None,
            },
            6_100,
        );
        assert!(probe2
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { .. })));
        assert!(probe2
            .iter()
            .any(|e| matches!(e, KernelEffect::PlayCustomSound { .. })));
    }

    #[test]
    fn presence_keepalive_schedules_and_resyncs_while_active_or_privacy_silenced() {
        let mut kernel = AttentionKernel::default();
        // Continuous active desktop use across >45s without state changes.
        let focus = kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "main".into(),
                focused: true,
            },
            1_000,
        );
        assert!(focus.iter().any(|e| matches!(
            e,
            KernelEffect::SyncDesktopPresenceToDaemon {
                any_focused: true,
                active_recently: true,
                privacy_silence: false,
                ..
            }
        )));

        // Human interaction at 20s pushes away deadline to 50_001, so keepalive at 46_000 wins.
        let obs1 = kernel.apply(
            AttentionInput::Observe {
                window_label: "main".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s1".into()),
                interacted_at_ms: Some(20_000),
            },
            20_000,
        );
        // Observe changed observed_session from None -> Some("local:s1"), syncing at 20_000.
        assert!(obs1
            .iter()
            .any(|e| matches!(e, KernelEffect::SyncDesktopPresenceToDaemon { .. })));

        // Subsequent interaction on same session keeps away deadline fresh past keepalive (65_000).
        let obs2 = kernel.apply(
            AttentionInput::Observe {
                window_label: "main".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s1".into()),
                interacted_at_ms: Some(45_000),
            },
            45_000,
        );
        assert!(!obs2
            .iter()
            .any(|e| matches!(e, KernelEffect::SyncDesktopPresenceToDaemon { .. })));
        assert_eq!(
            kernel.next_wake_ms(45_000),
            Some(20_000 + PRESENCE_KEEPALIVE_MS)
        );
        assert!(obs2.iter().any(|e| matches!(
            e,
            KernelEffect::ScheduleTimer { wake_at_ms } if *wake_at_ms == 20_000 + PRESENCE_KEEPALIVE_MS
        )));

        // At 65_000 (45s after last sync at 20_000), Tick emits keepalive sync.
        let keepalive = kernel.apply(AttentionInput::Tick, 20_000 + PRESENCE_KEEPALIVE_MS);
        assert!(keepalive.iter().any(|e| matches!(
            e,
            KernelEffect::SyncDesktopPresenceToDaemon {
                any_focused: true,
                active_recently: true,
                privacy_silence: false,
                ..
            }
        )));

        // Unfocused with privacy_silence = true also schedules and emits 45s keepalives.
        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "main".into(),
                focused: false,
            },
            70_000,
        );
        let mut silenced = kernel.settings.clone();
        silenced.privacy_silence = true;
        let enable = kernel.apply(AttentionInput::UpdateSettings(silenced), 71_000);
        assert!(enable.iter().any(|e| matches!(
            e,
            KernelEffect::ScheduleTimer { wake_at_ms } if *wake_at_ms == 71_000 + PRESENCE_KEEPALIVE_MS
        )));
        let priv_keepalive = kernel.apply(AttentionInput::Tick, 71_000 + PRESENCE_KEEPALIVE_MS);
        assert!(priv_keepalive.iter().any(|e| matches!(
            e,
            KernelEffect::SyncDesktopPresenceToDaemon {
                any_focused: false,
                active_recently: false,
                privacy_silence: true,
                ..
            }
        )));
    }

    #[test]
    fn handle_observe_only_acks_interacted_window_and_observed_auto_ack_forwards_to_daemon() {
        let mut kernel = AttentionKernel::default();
        let s1 = sess("s1");
        let s2 = sess("s2");

        for (key, ep) in [(&s1, "ep-1"), (&s2, "ep-2")] {
            kernel.apply(
                AttentionInput::SessionState {
                    key: key.clone(),
                    episode_id: Some(ep.into()),
                    kind: Some(AttentionKind::Approval),
                    title: "Approve".into(),
                    body: "Run?".into(),
                    workspace_label: None,
                    worktree_label: None,
                    agent_label: None,
                    target: None,
                    prompt_action: None,
                    turn_duration_ms: None,
                    suppressed: false,
                    initial_triage: None,
                },
                1_000,
            );
        }

        // Both win-a (s1) and win-b (s2) are marked focused (e.g. before win-a blur arrives).
        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "win-a".into(),
                focused: true,
            },
            2_000,
        );
        kernel.apply(
            AttentionInput::Observe {
                window_label: "win-a".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s1".into()),
                interacted_at_ms: None,
            },
            2_000,
        );
        kernel.apply(
            AttentionInput::WindowFocus {
                window_label: "win-b".into(),
                focused: true,
            },
            2_100,
        );
        // Human interaction in win-b must ONLY ack s2, leaving s1 Active.
        let obs_b = kernel.apply(
            AttentionInput::Observe {
                window_label: "win-b".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s2".into()),
                interacted_at_ms: Some(2_200),
            },
            2_200,
        );
        assert_eq!(
            kernel.items.get(&s2).unwrap().status,
            AttentionStatus::Acknowledged
        );
        assert_eq!(
            kernel.items.get(&s1).unwrap().status,
            AttentionStatus::Active
        );
        assert!(obs_b.iter().any(|e| matches!(
            e,
            KernelEffect::ForwardAckToDaemon { key, episode_id }
                if key == &s2 && episode_id.as_deref() == Some("ep-2")
        )));

        // Direct observed auto-ack in handle_session_state forwards ack to daemon.
        let obs_state = kernel.apply(
            AttentionInput::SessionState {
                key: s2.clone(),
                episode_id: Some("ep-2b".into()),
                kind: Some(AttentionKind::Question),
                title: "Question".into(),
                body: "Answer?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            2_300,
        );
        assert_eq!(
            kernel.items.get(&s2).unwrap().status,
            AttentionStatus::Acknowledged
        );
        assert!(obs_state.iter().any(|e| matches!(
            e,
            KernelEffect::ForwardAckToDaemon { key, episode_id }
                if key == &s2 && episode_id.as_deref() == Some("ep-2b")
        )));

        // Observed auto-ack in handle_tick (due_settle) forwards ack to daemon.
        let s3 = sess("s3");
        kernel.apply(
            AttentionInput::SessionState {
                key: s3.clone(),
                episode_id: Some("ep-3".into()),
                kind: Some(AttentionKind::Completed),
                title: "Done".into(),
                body: "Task done".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            3_000,
        );
        kernel.apply(
            AttentionInput::Observe {
                window_label: "win-b".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s3".into()),
                interacted_at_ms: None,
            },
            4_000,
        );
        let settle_obs = kernel.apply(AttentionInput::Tick, 3_000 + DONE_SETTLE_MS);
        assert_eq!(
            kernel.items.get(&s3).unwrap().status,
            AttentionStatus::Acknowledged
        );
        assert!(settle_obs.iter().any(|e| matches!(
            e,
            KernelEffect::ForwardAckToDaemon { key, episode_id }
                if key == &s3 && episode_id.as_deref() == Some("ep-3")
        )));

        // Observed auto-ack in handle_tick (due_snooze) forwards ack to daemon.
        let s4 = sess("s4");
        kernel.apply(
            AttentionInput::SessionState {
                key: s4.clone(),
                episode_id: Some("ep-4".into()),
                kind: Some(AttentionKind::Approval),
                title: "Approve".into(),
                body: "Run?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            6_000,
        );
        kernel.apply(
            AttentionInput::Action(AttentionAction::Snooze {
                key: s4.clone(),
                until_ms: 10_000,
            }),
            6_100,
        );
        kernel.apply(
            AttentionInput::Observe {
                window_label: "win-b".into(),
                activity_mode: "worktrees".into(),
                active_session_ref: Some("local:s4".into()),
                interacted_at_ms: None,
            },
            9_000,
        );
        let snooze_obs = kernel.apply(AttentionInput::Tick, 10_000);
        assert_eq!(
            kernel.items.get(&s4).unwrap().status,
            AttentionStatus::Acknowledged
        );
        assert!(snooze_obs.iter().any(|e| matches!(
            e,
            KernelEffect::ForwardAckToDaemon { key, episode_id }
                if key == &s4 && episode_id.as_deref() == Some("ep-4")
        )));
    }

    #[test]
    fn early_tick_rearms_pending_timer_without_disarming() {
        let mut kernel = AttentionKernel::default();
        let s1 = sess("s-early");
        let pending = kernel.apply(
            AttentionInput::SessionState {
                key: s1.clone(),
                episode_id: Some("ep-early".into()),
                kind: Some(AttentionKind::Completed),
                title: "Done".into(),
                body: "Complete".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_000,
        );
        assert!(pending
            .iter()
            .any(|e| matches!(e, KernelEffect::ScheduleTimer { wake_at_ms: 3_000 })));

        // Early tick before deadline must NOT fire settle and MUST re-emit ScheduleTimer.
        let early = kernel.apply(AttentionInput::Tick, 2_000);
        assert!(!early
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { .. })));
        assert!(early
            .iter()
            .any(|e| matches!(e, KernelEffect::ScheduleTimer { wake_at_ms: 3_000 })));

        // Actual deadline fires settle cleanly.
        let due = kernel.apply(AttentionInput::Tick, 3_000);
        assert!(due
            .iter()
            .any(|e| matches!(e, KernelEffect::ShowDesktopBanner { key, .. } if key == &s1)));
    }

    #[test]
    fn cold_restore_initial_triage_settled_and_snoozed_never_flash_badge() {
        let mut kernel = AttentionKernel::default();
        let settled_key = sess("s-cold-settled");
        let snoozed_key = sess("s-cold-snoozed");

        let settled_effects = kernel.apply(
            AttentionInput::SessionState {
                key: settled_key.clone(),
                episode_id: Some("ep-settled".into()),
                kind: Some(AttentionKind::Completed),
                title: "Claude finished".into(),
                body: "Already settled".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: Some(sess_target("s-cold-settled")),
                prompt_action: None,
                turn_duration_ms: Some(80_000),
                suppressed: true,
                initial_triage: Some(InitialTriage::Settled),
            },
            1_000,
        );
        assert_eq!(
            kernel.items.get(&settled_key).unwrap().status,
            AttentionStatus::Settled
        );
        assert!(!kernel.items.get(&settled_key).unwrap().banner_shown);
        assert_eq!(kernel.compute_counts().dock_badge, 0);
        assert!(!settled_effects.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. }
                | KernelEffect::PlayCustomSound { .. }
                | KernelEffect::SetBadgeAndTray { .. }
        )));

        let snoozed_effects = kernel.apply(
            AttentionInput::SessionState {
                key: snoozed_key.clone(),
                episode_id: Some("ep-snoozed".into()),
                kind: Some(AttentionKind::Approval),
                title: "Approve".into(),
                body: "Snoozed before restart".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: Some(sess_target("s-cold-snoozed")),
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: true,
                initial_triage: Some(InitialTriage::Snoozed { until_ms: 10_000 }),
            },
            1_000,
        );
        assert_eq!(
            kernel.items.get(&snoozed_key).unwrap().status,
            AttentionStatus::Snoozed { until_ms: 10_000 }
        );
        assert!(!kernel.items.get(&snoozed_key).unwrap().banner_shown);
        assert_eq!(kernel.compute_counts().dock_badge, 0);
        assert!(!snoozed_effects.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. }
                | KernelEffect::PlayCustomSound { .. }
                | KernelEffect::SetBadgeAndTray { .. }
        )));
        assert!(snoozed_effects
            .iter()
            .any(|e| matches!(e, KernelEffect::ScheduleTimer { wake_at_ms: 10_000 })));

        // When the snooze expires, the session activates and raises badge to 1 cleanly.
        let wake = kernel.apply(AttentionInput::Tick, 10_000);
        assert!(wake.iter().any(
            |e| matches!(e, KernelEffect::ShowDesktopBanner { key, .. } if key == &snoozed_key)
        ));
        assert!(wake
            .iter()
            .any(|e| matches!(e, KernelEffect::SetBadgeAndTray { count: 1 })));
        assert_eq!(kernel.compute_counts().dock_badge, 1);
    }

    #[test]
    fn snooze_expiry_respects_per_kind_settings_and_does_not_double_count_episode_alerts() {
        let mut settings = NotificationSettings::default();
        settings.agent_task_complete = true;
        settings.terminal_bell = true;
        settings.osc_notifications = true;
        settings.custom_sound_id = "custom".into();
        settings.custom_sound_path = Some("/tmp/alert.wav".into());
        let mut kernel = AttentionKernel::new(settings);

        // 1. Agent session snooze wake with agent_task_complete = true does NOT double-count episode alerts.
        let agent_key = sess("s-snooze-agent");
        kernel.apply(
            AttentionInput::SessionState {
                key: agent_key.clone(),
                episode_id: Some("ep-agent".into()),
                kind: Some(AttentionKind::Approval),
                title: "Approval".into(),
                body: "Run command?".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_000,
        );
        assert_eq!(kernel.alerts_for_episode(&agent_key, "ep-agent"), 1);

        kernel.apply(
            AttentionInput::Action(AttentionAction::Snooze {
                key: agent_key.clone(),
                until_ms: 5_000,
            }),
            1_500,
        );
        let wake_enabled = kernel.apply(AttentionInput::Tick, 5_000);
        assert!(wake_enabled.iter().any(
            |e| matches!(e, KernelEffect::ShowDesktopBanner { key, .. } if key == &agent_key)
        ));
        assert_eq!(kernel.alerts_for_episode(&agent_key, "ep-agent"), 1);

        // Snooze again, then disable agent_task_complete -> wakes to Active WITHOUT banner/sound.
        kernel.apply(
            AttentionInput::Action(AttentionAction::Snooze {
                key: agent_key.clone(),
                until_ms: 10_000,
            }),
            5_500,
        );
        let mut agent_off = kernel.settings.clone();
        agent_off.agent_task_complete = false;
        kernel.apply(AttentionInput::UpdateSettings(agent_off), 6_000);
        let wake_agent_off = kernel.apply(AttentionInput::Tick, 10_000);
        assert_eq!(
            kernel.items.get(&agent_key).unwrap().status,
            AttentionStatus::Active
        );
        assert!(!kernel.items.get(&agent_key).unwrap().banner_shown);
        assert!(!wake_agent_off.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. } | KernelEffect::PlayCustomSound { .. }
        )));
        assert_eq!(kernel.alerts_for_episode(&agent_key, "ep-agent"), 1);

        // 2. TerminalBell snooze wake respects terminal_bell = false.
        let bell_key = sess("s-snooze-bell");
        kernel.apply(
            AttentionInput::TerminalBell {
                key: bell_key.clone(),
                title: "Bell".into(),
                body: "Ring".into(),
                workspace_label: None,
                worktree_label: None,
                target: None,
            },
            11_000,
        );
        kernel.apply(
            AttentionInput::Action(AttentionAction::Snooze {
                key: bell_key.clone(),
                until_ms: 15_000,
            }),
            11_500,
        );
        let mut bell_off = kernel.settings.clone();
        bell_off.terminal_bell = false;
        kernel.apply(AttentionInput::UpdateSettings(bell_off), 12_000);
        let wake_bell_off = kernel.apply(AttentionInput::Tick, 15_000);
        assert_eq!(
            kernel.items.get(&bell_key).unwrap().status,
            AttentionStatus::Active
        );
        assert!(!kernel.items.get(&bell_key).unwrap().banner_shown);
        assert!(!wake_bell_off.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. } | KernelEffect::PlayCustomSound { .. }
        )));

        // 3. OscNotification snooze wake respects osc_notifications = false.
        let osc_key = sess("s-snooze-osc");
        kernel.apply(
            AttentionInput::OscNotification {
                key: osc_key.clone(),
                title: "OSC".into(),
                body: "Build finished".into(),
                target: None,
            },
            16_000,
        );
        kernel.apply(
            AttentionInput::Action(AttentionAction::Snooze {
                key: osc_key.clone(),
                until_ms: 20_000,
            }),
            16_500,
        );
        let mut osc_off = kernel.settings.clone();
        osc_off.osc_notifications = false;
        kernel.apply(AttentionInput::UpdateSettings(osc_off), 17_000);
        let wake_osc_off = kernel.apply(AttentionInput::Tick, 20_000);
        assert_eq!(
            kernel.items.get(&osc_key).unwrap().status,
            AttentionStatus::Active
        );
        assert!(!kernel.items.get(&osc_key).unwrap().banner_shown);
        assert!(!wake_osc_off.iter().any(|e| matches!(
            e,
            KernelEffect::ShowDesktopBanner { .. } | KernelEffect::PlayCustomSound { .. }
        )));
    }

    #[test]
    fn remove_item_session_clear_and_tick_prune_transient_maps() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        let mut kernel = AttentionKernel::new(settings);

        let s1 = sess("s-prune-remove");
        let s2 = sess("s-prune-clear");
        let s3 = sess("s-prune-tick");

        // Populate last_bell_ms, last_agent_completed_ms, mutes.chatty, delivered_mobile_push_keys.
        for key in [&s1, &s2, &s3] {
            kernel.apply(
                AttentionInput::TerminalBell {
                    key: key.clone(),
                    title: "Bell".into(),
                    body: "Ping".into(),
                    workspace_label: None,
                    worktree_label: None,
                    target: None,
                },
                1_000,
            );
            kernel.apply(
                AttentionInput::SessionState {
                    key: key.clone(),
                    episode_id: Some("ep-1".into()),
                    kind: Some(AttentionKind::Completed),
                    title: "Done".into(),
                    body: "Finished".into(),
                    workspace_label: None,
                    worktree_label: None,
                    agent_label: None,
                    target: None,
                    prompt_action: None,
                    turn_duration_ms: None,
                    suppressed: false,
                    initial_triage: None,
                },
                1_200,
            );
            kernel.record_mobile_push_delivered(&key.stable_id(), "phone-1");
        }
        // Mute s2 to confirm SessionState { kind: None } prunes chatty without unmuting.
        kernel.apply(
            AttentionInput::Action(AttentionAction::MuteSession {
                session_ref: "local:s-prune-clear".into(),
                muted: true,
            }),
            1_250,
        );
        assert_eq!(kernel.last_bell_ms.len(), 3);
        assert_eq!(kernel.last_agent_completed_ms.len(), 3);
        assert_eq!(kernel.delivered_mobile_push_keys.len(), 3);
        assert_eq!(kernel.mutes.chatty.tracked_session_count(), 3);

        // RemoveItem prunes all transient maps for s1.
        kernel.apply(AttentionInput::RemoveItem { key: s1.clone() }, 1_300);
        assert!(!kernel.last_bell_ms.contains_key(&s1));
        assert!(!kernel.last_agent_completed_ms.contains_key(&s1));
        assert!(!kernel
            .delivered_mobile_push_keys
            .contains_key(&s1.stable_id()));
        assert_eq!(
            kernel
                .mutes
                .chatty
                .alert_count("local:s-prune-remove", 1_300),
            0
        );

        // SessionState { kind: None } prunes all transient maps for s2 while keeping its mute flag.
        kernel.apply(
            AttentionInput::SessionState {
                key: s2.clone(),
                episode_id: None,
                kind: None,
                title: String::new(),
                body: String::new(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: None,
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            1_400,
        );
        assert!(!kernel.last_bell_ms.contains_key(&s2));
        assert!(!kernel.last_agent_completed_ms.contains_key(&s2));
        assert!(!kernel
            .delivered_mobile_push_keys
            .contains_key(&s2.stable_id()));
        assert_eq!(
            kernel
                .mutes
                .chatty
                .alert_count("local:s-prune-clear", 1_400),
            0
        );
        assert!(kernel.mutes.is_muted("local:s-prune-clear"));

        // Tick past CHATTY_WINDOW_MS expires stale entries for s3 in all three timing maps.
        kernel.apply(AttentionInput::Tick, 100_000);
        assert!(kernel.last_bell_ms.is_empty());
        assert!(kernel.last_agent_completed_ms.is_empty());
        assert_eq!(kernel.mutes.chatty.tracked_session_count(), 0);
    }

    #[test]
    fn ephemeral_system_items_evict_on_ack_settle_and_cap_at_limit() {
        let mut kernel = AttentionKernel::default();
        let mcp = AttentionKey::System {
            kind: SystemNoticeKind::Mcp,
            id: "mcp-1".into(),
        };
        let probe = AttentionKey::System {
            kind: SystemNoticeKind::TestProbe,
            id: "probe-1".into(),
        };
        let mic = AttentionKey::System {
            kind: SystemNoticeKind::RemoteMicrophone,
            id: "mic-1".into(),
        };

        for (key, ts) in [(&mcp, 1_000u64), (&probe, 1_100), (&mic, 1_200)] {
            kernel.apply(
                AttentionInput::LocalSubmit {
                    key: key.clone(),
                    kind: AttentionKind::System,
                    title: "Notice".into(),
                    body: "Body".into(),
                    episode_id: None,
                    target: None,
                },
                ts,
            );
        }

        // Acknowledge evicts System::Mcp from kernel.items and withdraws its banner.
        let ack_mcp = kernel.apply(
            AttentionInput::Action(AttentionAction::Acknowledge { key: mcp.clone() }),
            1_300,
        );
        assert!(!kernel.items.contains_key(&mcp));
        assert!(ack_mcp
            .iter()
            .any(|e| matches!(e, KernelEffect::WithdrawDesktopBanner { key } if key == &mcp)));

        // Settle evicts System::TestProbe from kernel.items and withdraws its banner.
        let settle_probe = kernel.apply(
            AttentionInput::Action(AttentionAction::Settle { key: probe.clone() }),
            1_400,
        );
        assert!(!kernel.items.contains_key(&probe));
        assert!(settle_probe
            .iter()
            .any(|e| matches!(e, KernelEffect::WithdrawDesktopBanner { key } if key == &probe)));

        // Non-ephemeral RemoteMicrophone stays tracked when acknowledged.
        kernel.apply(
            AttentionInput::Action(AttentionAction::Acknowledge { key: mic.clone() }),
            1_500,
        );
        assert_eq!(
            kernel.items.get(&mic).unwrap().status,
            AttentionStatus::Acknowledged
        );

        // Repeated MCP/TestProbe notices cap at MAX_EPHEMERAL_SYSTEM_ITEMS, evicting oldest.
        let total = MAX_EPHEMERAL_SYSTEM_ITEMS + 10;
        let mut withdrawn_count = 0usize;
        for idx in 0..total {
            let key = AttentionKey::System {
                kind: if idx % 2 == 0 {
                    SystemNoticeKind::Mcp
                } else {
                    SystemNoticeKind::TestProbe
                },
                id: format!("ephemeral-{idx:03}"),
            };
            let eff = kernel.apply(
                AttentionInput::LocalSubmit {
                    key,
                    kind: AttentionKind::System,
                    title: format!("Notice {idx}"),
                    body: "Body".into(),
                    episode_id: None,
                    target: None,
                },
                2_000 + idx as u64,
            );
            withdrawn_count += eff
                .iter()
                .filter(|e| matches!(e, KernelEffect::WithdrawDesktopBanner { .. }))
                .count();
        }
        let retained_ephemeral = kernel
            .items
            .keys()
            .filter(|k| AttentionKernel::is_ephemeral_system_key(k))
            .count();
        assert_eq!(retained_ephemeral, MAX_EPHEMERAL_SYSTEM_ITEMS);
        assert_eq!(withdrawn_count, 10);
        // Oldest item (idx 0) was evicted; newest item was retained.
        assert!(!kernel.items.contains_key(&AttentionKey::System {
            kind: SystemNoticeKind::Mcp,
            id: "ephemeral-000".into(),
        }));
        assert!(kernel.items.contains_key(&AttentionKey::System {
            kind: if (total - 1) % 2 == 0 {
                SystemNoticeKind::Mcp
            } else {
                SystemNoticeKind::TestProbe
            },
            id: format!("ephemeral-{:03}", total - 1),
        }));
    }

    #[test]
    fn snapshot_dirty_matches_full_before_after_diff_across_all_transitions() {
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings.include_mail_in_dock_badge = false;
        let mut kernel = AttentionKernel::new(settings.clone());

        let step = |kernel: &mut AttentionKernel,
                    input: AttentionInput,
                    now_ms: u64,
                    label: &str| {
            let before = kernel.snapshot();
            let effects = kernel.apply(input, now_ms);
            let after = kernel.snapshot();
            let actually_changed = after.items != before.items
                || after.counts != before.counts
                || after.chatty_prompt != before.chatty_prompt
                || after.muted_sessions != before.muted_sessions;
            let published = effects
                .iter()
                .any(|e| matches!(e, KernelEffect::PublishSnapshot(_)));
            assert_eq!(
                published, actually_changed,
                "snapshot_dirty mismatch on step '{label}': published={published} actually_changed={actually_changed}"
            );
            assert!(
                !kernel.snapshot_dirty,
                "snapshot_dirty must be cleared after apply on step '{label}'"
            );
        };

        // No-op focus/observe/tick on empty kernel.
        step(
            &mut kernel,
            AttentionInput::WindowFocus {
                window_label: "main".into(),
                focused: true,
            },
            1_000,
            "focus_empty",
        );
        step(
            &mut kernel,
            AttentionInput::Observe {
                window_label: "main".into(),
                activity_mode: "terminal".into(),
                active_session_ref: Some("local:other".into()),
                interacted_at_ms: Some(1_050),
            },
            1_050,
            "observe_empty",
        );
        step(&mut kernel, AttentionInput::Tick, 1_100, "tick_empty");

        // Completed enters PendingSettle (not snapshot-visible yet!).
        step(
            &mut kernel,
            AttentionInput::SessionState {
                key: sess("s1"),
                episode_id: Some("ep-1".into()),
                kind: Some(AttentionKind::Completed),
                title: "Done".into(),
                body: "Finished".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: Some(sess_target("s1")),
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            2_000,
            "completed_pending_settle",
        );
        // Idempotent repeat of same episode -> no-op.
        step(
            &mut kernel,
            AttentionInput::SessionState {
                key: sess("s1"),
                episode_id: Some("ep-1".into()),
                kind: Some(AttentionKind::Completed),
                title: "Done".into(),
                body: "Finished".into(),
                workspace_label: None,
                worktree_label: None,
                agent_label: None,
                target: Some(sess_target("s1")),
                prompt_action: None,
                turn_duration_ms: None,
                suppressed: false,
                initial_triage: None,
            },
            2_100,
            "completed_idempotent",
        );
        // Tick past settle -> becomes Active (snapshot-visible!).
        step(
            &mut kernel,
            AttentionInput::Tick,
            2_000 + DONE_SETTLE_MS,
            "tick_settle_fires",
        );
        // Bell on s2 -> Active; second bell within throttle -> no-op.
        step(
            &mut kernel,
            AttentionInput::TerminalBell {
                key: sess("s2"),
                title: "Bell".into(),
                body: "Ding".into(),
                workspace_label: None,
                worktree_label: None,
                target: Some(sess_target("s2")),
            },
            5_000,
            "bell_active",
        );
        step(
            &mut kernel,
            AttentionInput::TerminalBell {
                key: sess("s2"),
                title: "Bell".into(),
                body: "Ding".into(),
                workspace_label: None,
                worktree_label: None,
                target: Some(sess_target("s2")),
            },
            5_100,
            "bell_throttled_noop",
        );
        // Mail item + toggle include_mail_in_dock_badge -> counts change!
        let mail_key = AttentionKey::Mail {
            account_id: "a1".into(),
            email_id: "m1".into(),
        };
        step(
            &mut kernel,
            AttentionInput::LocalSubmit {
                key: mail_key.clone(),
                kind: AttentionKind::Mail,
                title: "Mail".into(),
                body: "Hello".into(),
                episode_id: Some("mail-1".into()),
                target: None,
            },
            6_000,
            "mail_submit",
        );
        let mut with_mail_badge = settings.clone();
        with_mail_badge.include_mail_in_dock_badge = true;
        step(
            &mut kernel,
            AttentionInput::UpdateSettings(with_mail_badge.clone()),
            6_100,
            "settings_include_mail_on",
        );
        // Repeating same settings -> no-op!
        step(
            &mut kernel,
            AttentionInput::UpdateSettings(with_mail_badge.clone()),
            6_200,
            "settings_noop",
        );
        // Toggle terminal_bell off while s2 Bell is active -> counts change!
        let mut bell_off = with_mail_badge.clone();
        bell_off.terminal_bell = false;
        step(
            &mut kernel,
            AttentionInput::UpdateSettings(bell_off.clone()),
            6_300,
            "settings_bell_off",
        );
        // Snooze, idempotent unmute, mute, move, settle, window close.
        step(
            &mut kernel,
            AttentionInput::Action(AttentionAction::Snooze {
                key: sess("s1"),
                until_ms: 20_000,
            }),
            7_000,
            "snooze_s1",
        );
        step(
            &mut kernel,
            AttentionInput::Action(AttentionAction::MuteSession {
                session_ref: "local:s2".into(),
                muted: false,
            }),
            7_100,
            "unmute_noop",
        );
        step(
            &mut kernel,
            AttentionInput::Action(AttentionAction::MuteSession {
                session_ref: "local:s2".into(),
                muted: true,
            }),
            7_200,
            "mute_s2",
        );
        step(
            &mut kernel,
            AttentionInput::MoveItem {
                from: sess("s2"),
                to: sess("s2-moved"),
                seen_at_ms: None,
            },
            7_300,
            "move_s2",
        );
        step(
            &mut kernel,
            AttentionInput::Action(AttentionAction::Settle {
                key: mail_key.clone(),
            }),
            7_400,
            "settle_mail",
        );
        step(
            &mut kernel,
            AttentionInput::WindowClosed {
                window_label: "main".into(),
            },
            7_500,
            "window_closed_noop",
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_attention_kernel_apply_noop_burst() {
        let mut kernel = AttentionKernel::default();
        for i in 0..1_000usize {
            let key = AttentionKey::Mail {
                account_id: "acct-bench".into(),
                email_id: format!("msg-{i:04}"),
            };
            kernel.apply(
                AttentionInput::LocalSubmit {
                    key,
                    kind: AttentionKind::Mail,
                    title: format!("Attention Subject Line #{i} for Benchmark Payload"),
                    body: format!(
                        "Detailed attention body payload #{i} with enough text to reflect real alerts."
                    ),
                    episode_id: Some(format!("ep-{i:04}")),
                    target: None,
                },
                1_000 + i as u64,
            );
        }

        let iterations = 100usize;
        let t0 = std::time::Instant::now();
        for i in 0..iterations {
            let effects = kernel.apply(
                AttentionInput::WindowFocus {
                    window_label: "main".into(),
                    focused: i % 2 == 0,
                },
                100_000 + i as u64 * 10,
            );
            assert!(
                !effects
                    .iter()
                    .any(|e| matches!(e, KernelEffect::PublishSnapshot(_))),
                "no-op WindowFocus must not publish snapshot"
            );
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH attention_kernel_apply_noop items=1000 events={} elapsed_ms={:.4} per_event_us={:.2}",
            iterations,
            elapsed_ms,
            (elapsed_ms * 1000.0) / iterations as f64
        );
    }
}
