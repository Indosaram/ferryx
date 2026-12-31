use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A turn at least this long counts as long for [`FinishedMode::LongTurns`] (60 seconds).
pub const LONG_TURN_MS: u64 = 60_000;
/// Maximum rendered length of a notification title.
pub const MAX_TITLE_LEN: usize = 80;
/// Maximum rendered length of a notification body.
pub const MAX_BODY_LEN: usize = 160;

/// Strip control characters and collapse pathological whitespace.
///
/// Terminal titles and agent labels are attacker-adjacent input: they can
/// carry escape sequences, newlines, or padding designed to spoof notification
/// text. Everything below `0x20` plus DEL and the Unicode line separators is
/// replaced by a space, then runs of whitespace collapse to one space.
pub fn sanitize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;

    for ch in raw.chars() {
        let is_blank = ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '\u{2028}' | '\u{2029}' | '\u{feff}');

        if is_blank {
            pending_space = !out.is_empty();
            continue;
        }

        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }

    out
}

/// Truncate on a character boundary, appending an ellipsis when shortened.
pub fn truncate_text(text: &str, max_len: usize) -> String {
    if text.chars().count() <= max_len {
        return text.to_string();
    }
    if max_len == 0 {
        return String::new();
    }

    // Reserve one character for the ellipsis.
    let keep = max_len.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('\u{2026}');
    out
}

/// Serialization or validation error in `ferryx-notify`.
#[derive(Debug, Error)]
pub enum NotifyError {
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Globally unique, injective identity for any attention item or OS banner.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AttentionKey {
    #[serde(rename_all = "camelCase")]
    Session {
        host_id: String,
        backend_session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Mail {
        account_id: String,
        email_id: String,
    },
    #[serde(rename_all = "camelCase")]
    BrowserApproval { approval_id: String },
    #[serde(rename_all = "camelCase")]
    BrowserPage {
        origin: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    SupervisorChat { thread_id: String },
    #[serde(rename_all = "camelCase")]
    SupervisorGoal { goal_id: String },
    #[serde(rename_all = "camelCase")]
    System { kind: SystemNoticeKind, id: String },
}

impl AttentionKey {
    /// Canonical `<host_id>:<backend_session_id>` reference for terminal session keys.
    pub fn session_ref(&self) -> Option<String> {
        match self {
            Self::Session {
                host_id,
                backend_session_id,
            } => Some(format!("{host_id}:{backend_session_id}")),
            _ => None,
        }
    }

    /// Injective length-prefixed identifier safe for OS banner tags and withdrawal matching.
    pub fn stable_id(&self) -> String {
        match self {
            Self::Session {
                host_id,
                backend_session_id,
            } => format!(
                "ferryx.s.{}:{}.{}",
                host_id.len(),
                host_id,
                backend_session_id
            ),
            Self::Mail {
                account_id,
                email_id,
            } => format!("ferryx.m.{}:{}.{}", account_id.len(), account_id, email_id),
            Self::BrowserApproval { approval_id } => {
                format!("ferryx.ba.{}:{}", approval_id.len(), approval_id)
            }
            Self::BrowserPage { origin, tag } => {
                let tag_str = tag.as_deref().unwrap_or("");
                format!(
                    "ferryx.bp.{}:{}.{}:{}",
                    origin.len(),
                    origin,
                    tag_str.len(),
                    tag_str
                )
            }
            Self::SupervisorChat { thread_id } => {
                format!("ferryx.sc.{}:{}", thread_id.len(), thread_id)
            }
            Self::SupervisorGoal { goal_id } => {
                format!("ferryx.sg.{}:{}", goal_id.len(), goal_id)
            }
            Self::System { kind, id } => {
                let prefix = match kind {
                    SystemNoticeKind::RemoteMicrophone => "mic",
                    SystemNoticeKind::Mcp => "mcp",
                    SystemNoticeKind::VaultApproval => "vault",
                    SystemNoticeKind::TestProbe => "test",
                    SystemNoticeKind::SessionDied => "died",
                };
                format!("ferryx.sys.{prefix}.{}:{}", id.len(), id)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SystemNoticeKind {
    RemoteMicrophone,
    Mcp,
    VaultApproval,
    TestProbe,
    /// A session death reported by a caller that has no backend session id to file it under.
    SessionDied,
}

impl SystemNoticeKind {
    /// The kind of the item a notice of this kind is filed as.
    pub fn attention_kind(self) -> AttentionKind {
        match self {
            Self::SessionDied => AttentionKind::SessionDied,
            Self::RemoteMicrophone | Self::Mcp | Self::VaultApproval | Self::TestProbe => {
                AttentionKind::System
            }
        }
    }

    /// Decision 1-A: TestProbe and RemoteMicrophone always present visibly even when foregrounded.
    pub fn always_present_in_foreground(self) -> bool {
        matches!(self, Self::TestProbe | Self::RemoteMicrophone)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionKind {
    Approval,
    Question,
    Failed,
    Completed,
    Bell,
    Mail,
    System,
    /// The session's process ended without the user closing it.
    SessionDied,
}

impl AttentionKind {
    pub fn is_needs_you(self) -> bool {
        matches!(self, Self::Approval | Self::Question | Self::Failed)
    }

    pub fn is_agent(self) -> bool {
        matches!(
            self,
            Self::Approval | Self::Question | Self::Failed | Self::Completed
        )
    }

    /// A bell never replaces an open item of this kind.
    pub fn outranks_bell(self) -> bool {
        self.is_agent() || self == Self::SessionDied
    }

    pub fn default_shelf(self) -> AttentionShelf {
        match self {
            Self::Approval | Self::Question | Self::Failed => AttentionShelf::Stage,
            Self::Completed | Self::Bell | Self::Mail | Self::System | Self::SessionDied => {
                AttentionShelf::Center
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionShelf {
    Stage,
    Center,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AttentionStatus {
    #[serde(rename_all = "camelCase")]
    PendingSettle {
        fires_at_ms: u64,
    },
    Active,
    Acknowledged,
    #[serde(rename_all = "camelCase")]
    Snoozed {
        until_ms: u64,
    },
    Settled,
}

impl AttentionStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }

    pub fn is_pending_or_active(&self) -> bool {
        matches!(self, Self::PendingSettle { .. } | Self::Active)
    }
}

/// Atomic initial triage state supplied on `AttentionInput::SessionState` so cold-restored
/// settled or snoozed episodes never enter `Active` or flash the dock badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InitialTriage {
    Settled,
    #[serde(rename_all = "camelCase")]
    Snoozed {
        until_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum NavigationTarget {
    #[serde(rename_all = "camelCase")]
    Session {
        host_id: String,
        backend_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_hint: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Mail {
        account_id: String,
        email_id: String,
    },
    #[serde(rename_all = "camelCase")]
    BrowserApproval {
        approval_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browser_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    SupervisorChat { thread_id: String },
    #[serde(rename_all = "camelCase")]
    SupervisorDecision {
        session_ref: String,
        prompt_id: String,
    },
}

/// Structured interactive prompt metadata attached optionally to an attention episode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PromptAction {
    #[serde(rename_all = "camelCase")]
    ToolApproval { tool_name: String, summary: String },
    #[serde(rename_all = "camelCase")]
    PermissionOverlay { scope: String },
    #[serde(rename_all = "camelCase")]
    AskOverlay {
        question: String,
        options: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Questions { count: u32 },
    #[serde(rename_all = "camelCase")]
    PlanReview { plan_title: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChattyPrompt {
    pub session_ref: String,
    pub count: u32,
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttentionItem {
    pub key: AttentionKey,
    pub kind: AttentionKind,
    pub shelf: AttentionShelf,
    pub status: AttentionStatus,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<NavigationTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_action: Option<PromptAction>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_duration_ms: Option<u64>,
    #[serde(default)]
    pub banner_shown: bool,
    #[serde(default)]
    pub muted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttentionCounts {
    pub dock_badge: u32,
    pub tray_count: u32,
    pub inbox_stage: u32,
    pub inbox_center: u32,
    pub supervisor_needs_you: u32,
    pub worktrees_badge: u32,
    pub mail_badge: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttentionSnapshot {
    pub revision: u64,
    pub items: Vec<AttentionItem>,
    pub stage: Vec<AttentionItem>,
    pub center: Vec<AttentionItem>,
    pub counts: AttentionCounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chatty_prompt: Option<ChattyPrompt>,
    #[serde(default)]
    pub muted_sessions: Vec<String>,
}

/// How hard an alert interrupts, decoupled from its severity. Maps onto APNs
/// `aps.interruption-level`.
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
            Self::Passive => "passive",
            Self::Active => "active",
            Self::TimeSensitive => "time-sensitive",
        }
    }
}

/// When a finished turn is pushed to mobile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FinishedMode {
    Off,
    #[default]
    LongTurns,
    EveryTurn,
}

impl FinishedMode {
    pub fn allows_ms(self, turn_duration_ms: Option<u64>) -> bool {
        match self {
            Self::Off => false,
            Self::LongTurns => turn_duration_ms.is_some_and(|ms| ms >= LONG_TURN_MS),
            Self::EveryTurn => true,
        }
    }
}

/// Per-kind loudness overrides; unset kinds use their default.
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
    pub fn merge(&mut self, update: &Self) {
        self.decision = update.decision.or(self.decision);
        self.finished = update.finished.or(self.finished);
        self.error = update.error.or(self.error);
    }
}

/// Canonical notification settings persisted in `<data_dir>/notification-settings.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NotificationSettings {
    pub enabled: bool,
    pub agent_task_complete: bool,
    pub terminal_bell: bool,
    pub osc_notifications: bool,
    /// Alert when a long shell command ends (needs OSC 133 marks from the shell).
    pub notify_on_finish: bool,
    pub attention_frame: bool,
    pub include_mail_in_dock_badge: bool,
    pub custom_sound_id: String,
    pub custom_sound_path: Option<String>,
    pub custom_sound_volume: f32,
    pub privacy_silence: bool,
    pub phone_needs_input: bool,
    pub phone_finished_mode: FinishedMode,
    pub phone_error_enabled: bool,
    pub phone_loudness: LoudnessOverrides,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            agent_task_complete: true,
            terminal_bell: false,
            osc_notifications: true,
            notify_on_finish: true,
            attention_frame: true,
            include_mail_in_dock_badge: false,
            custom_sound_id: "system".to_string(),
            custom_sound_path: None,
            custom_sound_volume: 0.8,
            privacy_silence: false,
            phone_needs_input: true,
            phone_finished_mode: FinishedMode::LongTurns,
            phone_error_enabled: true,
            phone_loudness: LoudnessOverrides::default(),
        }
    }
}

impl NotificationSettings {
    /// Clamps numeric settings into valid bounds.
    pub fn normalized(mut self) -> Self {
        if self.custom_sound_volume.is_nan() {
            self.custom_sound_volume = 0.8;
        } else {
            self.custom_sound_volume = self.custom_sound_volume.clamp(0.0, 1.0);
        }
        self
    }

    pub fn from_json_str(raw: &str) -> Result<Self, NotifyError> {
        let parsed: Self = serde_json::from_str(raw)?;
        Ok(parsed.normalized())
    }

    pub fn to_json_string(&self) -> Result<String, NotifyError> {
        Ok(serde_json::to_string_pretty(self)?)
    }
}
