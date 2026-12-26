//! Pure notification domain types and content policy.
//!
//! Nothing in this module touches the OS. Content formatting, sanitization,
//! permission normalization, and audio request validation all live here so
//! they can be unit tested without displaying real notifications or opening
//! an audio device.

// allow: SIZE_OK — the pure notification domain plus its in-file test module.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Maximum rendered length of a notification title.
pub const MAX_TITLE_LEN: usize = 80;
/// Maximum rendered length of a notification body.
pub const MAX_BODY_LEN: usize = 160;
/// Upper bound for a custom notification sound file.
pub const MAX_AUDIO_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// Number of background notifications within [`CHATTY_WINDOW_SECS`] that marks a session chatty.
pub const CHATTY_THRESHOLD: u32 = 10;
/// Rolling window (in seconds) used by the per-session chatty burst tracker.
pub const CHATTY_WINDOW_SECS: u64 = 60;
/// Audio extensions matching the enabled `rodio` decoder feature set.
pub const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &["wav", "mp3", "flac", "ogg", "oga", "m4a", "mp4"];

/// Format an unread count into an application badge label.
///
/// Returns `Some(decimal_string)` when count > 0, and `None` when count == 0.
pub fn format_badge_label(count: u32) -> Option<String> {
    if count == 0 {
        None
    } else {
        Some(count.to_string())
    }
}

/// Signal emitted when a background session reaches [`CHATTY_THRESHOLD`] alerts
/// within [`CHATTY_WINDOW_SECS`], inviting the UI to offer one-click session mute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChattyPrompt {
    pub session_id: String,
    pub count: u32,
    pub muted: bool,
}

/// Mail message target for a notification click.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailNotificationTarget {
    pub account_id: String,
    pub email_id: String,
}

/// Frontend destination a notification originated from: either a workspace/session
/// pane (`mail: None`) or a mail message (`mail: Some(...)`).
///
/// IDs travel unchanged from dispatch, through the OS payload, and back on click
/// so the UI can re-select the exact originating pane or email.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationTarget {
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail: Option<MailNotificationTarget>,
}

impl NotificationTarget {
    /// Whether this target identifies a routable destination: either a non-empty
    /// `(workspace_id, session_id)` terminal pane or a non-empty `(account_id, email_id)` mail item.
    pub fn is_valid(&self) -> bool {
        if let Some(mail) = &self.mail {
            !mail.account_id.trim().is_empty() && !mail.email_id.trim().is_empty()
        } else {
            !self.workspace_id.trim().is_empty() && !self.session_id.trim().is_empty()
        }
    }

    /// Stable per-target key used by the ordering fence and Linux click-waiter registry.
    pub fn fence_key(&self) -> (String, String) {
        if let Some(mail) = &self.mail {
            (format!("mail:{}", mail.account_id), mail.email_id.clone())
        } else {
            (self.workspace_id.clone(), self.session_id.clone())
        }
    }
}

/// Stable macOS notification identifier for one notification target.
///
/// `UNUserNotificationCenter` replaces a delivered notification when a new
/// request reuses its identifier, so keying the identifier by the target lets a
/// later prompt supersede the earlier banner instead of stacking duplicates,
/// and lets a withdrawal name exactly the banner to remove.
///
/// The prefix length keeps the encoding injective: without it
/// `("a.b", "c")` and `("a", "b.c")` would render identically.
pub fn notification_identifier_for_target(target: &NotificationTarget) -> String {
    if let Some(mail) = &target.mail {
        return format!(
            "ferryx.m.{}:{}.{}",
            mail.account_id.len(),
            mail.account_id,
            mail.email_id
        );
    }
    format!(
        "ferryx.s.{}:{}.{}",
        target.workspace_id.len(),
        target.workspace_id,
        target.session_id
    )
}

/// Application event that asked for a notification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NotificationSource {
    #[serde(alias = "agent-task-complete")]
    AgentTaskComplete,
    #[serde(alias = "terminal-bell")]
    TerminalBell,
    #[serde(alias = "mail-arrival")]
    MailArrival,
    #[serde(alias = "mail-reminder")]
    MailReminder,
    #[serde(alias = "mail-snooze")]
    MailSnooze,
    /// A remote desktop guest started talking into this host's virtual microphone;
    /// `agent_label` carries the guest's device name.
    RemoteMicrophone,
    #[default]
    Test,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotificationSound {
    #[default]
    System,
    Silent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotificationAttentionReason {
    Waiting,
    #[default]
    Done,
}

/// Why a dispatch did not result in a submitted notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotificationDispatchReason {
    PermissionRequired,
    BlockedBySystem,
    Unsupported,
    BackendError,
}

/// Frontend request to raise a native notification.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchNotificationRequest {
    pub source: NotificationSourceField,
    #[serde(default)]
    pub sound: NotificationSound,
    #[serde(default)]
    pub attention_reason: NotificationAttentionReason,
    #[serde(default)]
    pub notification_id: Option<String>,
    #[serde(default)]
    pub workspace_label: Option<String>,
    #[serde(default)]
    pub worktree_label: Option<String>,
    #[serde(default)]
    pub terminal_title: Option<String>,
    #[serde(default)]
    pub agent_label: Option<String>,
    #[serde(default)]
    pub mail_sender: Option<String>,
    #[serde(default)]
    pub mail_subject: Option<String>,
    #[serde(default)]
    pub mail_snippet: Option<String>,
    /// Controls what mail text appears in the OS banner: `"full"`, `"sender_subject"`,
    /// `"sender_only"`, or `"none"`.
    #[serde(default)]
    pub mail_preview: Option<String>,
    /// Pane or mail message to re-select when the user clicks the delivered notification.
    ///
    /// `None` for test and id-less notifications, which must not route focus.
    #[serde(default)]
    pub target: Option<NotificationTarget>,
    /// Optional structured prompt action attached to an agent attention notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_action: Option<ferryx_agent_control_proto::events::PromptAction>,
}

/// `source` defaults to `test` so a malformed payload cannot silently
/// impersonate an agent-completion notification.
pub type NotificationSourceField = NotificationSource;

/// Outcome of a dispatch attempt.
///
/// `submitted` means the request passed preflight and was handed to the
/// native backend. It never claims the user actually saw a banner: Focus
/// modes and notification-center policy are outside rorca's visibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchNotificationResult {
    pub submitted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<NotificationDispatchReason>,
    /// True when the dispatch was suppressed because the session is muted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
    /// Present when this dispatch crossed [`CHATTY_THRESHOLD`] in [`CHATTY_WINDOW_SECS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chatty_prompt: Option<ChattyPrompt>,
}

impl DispatchNotificationResult {
    pub fn submitted() -> Self {
        Self {
            submitted: true,
            reason: None,
            muted: false,
            chatty_prompt: None,
        }
    }

    /// A request the order fence dropped before it reached the backend.
    ///
    /// Not a rejection: nothing was wrong with the request, a newer dispatch or
    /// withdrawal for the same pane had already superseded it.
    pub fn suppressed() -> Self {
        Self {
            submitted: false,
            reason: None,
            muted: false,
            chatty_prompt: None,
        }
    }

    /// A request suppressed because background notifications for the session are muted.
    pub fn muted() -> Self {
        Self {
            submitted: false,
            reason: None,
            muted: true,
            chatty_prompt: None,
        }
    }

    pub fn rejected(reason: NotificationDispatchReason) -> Self {
        Self {
            submitted: false,
            reason: Some(reason),
            muted: false,
            chatty_prompt: None,
        }
    }

    pub fn with_chatty_prompt(mut self, chatty_prompt: Option<ChattyPrompt>) -> Self {
        self.chatty_prompt = chatty_prompt;
        self
    }
}

/// Rendered, sanitized notification text ready for the native backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationContent {
    pub title: String,
    pub body: String,
    pub sound: NotificationSound,
    /// Legacy click target for compatibility helpers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<NotificationTarget>,
    /// Canonical navigation target carrying `backend_session_id` (not frontend ID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navigation_target: Option<ferryx_notify::NavigationTarget>,
    /// Stable injective tag (`AttentionKey::stable_id()`) for OS banner replacement & withdrawal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_tag: Option<String>,
    /// Originating [`ferryx_notify::AttentionKey`] carried through OS payloads so clicks
    /// acknowledge the exact item that raised the banner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_key: Option<ferryx_notify::AttentionKey>,
    /// Whether the OS banner presents visibly when Ferryx is frontmost (Decision 1-A).
    #[serde(default)]
    pub present_in_foreground: bool,
}

impl NotificationContent {
    pub fn from_banner(
        key: &ferryx_notify::AttentionKey,
        banner: &ferryx_notify::BannerContent,
        present_in_foreground: bool,
        sound: bool,
    ) -> Self {
        let title = truncate_text(&sanitize_text(&banner.title), MAX_TITLE_LEN);
        let body = truncate_text(&sanitize_text(&banner.body), MAX_BODY_LEN);
        Self {
            title: if title.is_empty() {
                "Ferryx".to_string()
            } else {
                title
            },
            body,
            sound: if sound {
                NotificationSound::System
            } else {
                NotificationSound::Silent
            },
            target: None,
            navigation_target: banner.target.clone(),
            stable_tag: Some(key.stable_id()),
            attention_key: Some(key.clone()),
            present_in_foreground,
        }
    }
}

/// Host platform, reported so the UI can explain platform differences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NotificationPlatform {
    Macos,
    Windows,
    Linux,
    Other,
}

impl NotificationPlatform {
    pub fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Macos
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            Self::Other
        }
    }
}

/// Normalized authorization state across platforms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotificationAuthorization {
    NotDetermined,
    Authorized,
    Denied,
    Provisional,
    Unknown,
}

/// Cross-platform permission status.
///
/// `authoritative` distinguishes a real OS query (macOS `UNNotificationSettings`)
/// from a best-effort assumption. Tauri's desktop `permission_state()` always
/// returns `Granted`, so it is never used as the source of truth here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationPermissionStatusDto {
    pub platform: NotificationPlatform,
    pub supported: bool,
    pub authorization: NotificationAuthorization,
    pub alerts_enabled: Option<bool>,
    pub sounds_enabled: Option<bool>,
    pub badges_enabled: Option<bool>,
    pub requested: bool,
    pub authoritative: bool,
    pub can_open_settings: bool,
}

impl NotificationPermissionStatusDto {
    /// Non-authoritative status for platforms without a real permission query.
    pub fn non_authoritative(platform: NotificationPlatform, can_open_settings: bool) -> Self {
        Self {
            platform,
            supported: true,
            authorization: NotificationAuthorization::Unknown,
            alerts_enabled: None,
            sounds_enabled: None,
            badges_enabled: None,
            requested: false,
            authoritative: false,
            can_open_settings,
        }
    }

    pub fn unsupported(platform: NotificationPlatform) -> Self {
        Self {
            platform,
            supported: false,
            authorization: NotificationAuthorization::Unknown,
            alerts_enabled: None,
            sounds_enabled: None,
            badges_enabled: None,
            requested: false,
            authoritative: false,
            can_open_settings: false,
        }
    }

    /// True when an authoritative query proves the OS will drop notifications.
    pub fn is_blocked(&self) -> bool {
        self.authoritative && self.authorization == NotificationAuthorization::Denied
    }

    /// True when macOS has never been asked and no implicit prompt may occur.
    pub fn needs_permission_request(&self) -> bool {
        self.authoritative && self.authorization == NotificationAuthorization::NotDetermined
    }
}

/// Result of an explicit permission request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationPermissionRequestDto {
    /// Whether the platform reported the request itself as granted.
    pub granted: bool,
    /// Status re-queried after the request resolved.
    pub status: NotificationPermissionStatusDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Probe outcome describing notification readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotificationProbeOutcome {
    Submitted,
    Ready,
    PermissionRequired,
    BlockedBySystem,
    Unsupported,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationProbeResult {
    pub outcome: NotificationProbeOutcome,
    pub status: NotificationPermissionStatusDto,
    /// True only when a visible test notification was actually submitted.
    pub test_submitted: bool,
}

/// Why a custom sound did not play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlaySoundReason {
    NotFound,
    UnsupportedFormat,
    FileTooLarge,
    DecodeFailed,
    NoOutputDevice,
    Deduped,
    BackendError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaySoundResult {
    pub played: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<PlaySoundReason>,
}

impl PlaySoundResult {
    pub fn played() -> Self {
        Self {
            played: true,
            reason: None,
        }
    }

    pub fn failed(reason: PlaySoundReason) -> Self {
        Self {
            played: false,
            reason: Some(reason),
        }
    }
}

/// Audio file chosen through the native picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedAudioFile {
    pub path: PathBuf,
    pub display_name: String,
}

/// Result of asking the OS to open its notification settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenSystemSettingsResult {
    pub opened: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// Content policy
// ---------------------------------------------------------------------------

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

fn clean_field(value: Option<&str>) -> Option<String> {
    let cleaned = sanitize_text(value?);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Render final notification text for a dispatch request.
///
/// Deliberately conservative: no shell output, no agent prompt text, and no
/// absolute paths. Native notifications can appear on a lock screen, so only
/// short display labels the user already chose are included.
pub fn format_notification(request: &DispatchNotificationRequest) -> NotificationContent {
    let agent = clean_field(request.agent_label.as_deref());
    let worktree = clean_field(request.worktree_label.as_deref());
    let workspace = clean_field(request.workspace_label.as_deref());
    let terminal = clean_field(request.terminal_title.as_deref());

    let location = match (workspace, worktree) {
        (Some(ws), Some(wt)) if ws != wt => Some(format!("{ws} / {wt}")),
        (Some(ws), _) => Some(ws),
        (None, Some(wt)) => Some(wt),
        (None, None) => None,
    };

    let (title, body) = match request.source {
        NotificationSource::AgentTaskComplete => {
            let (action, fallback) = match request.attention_reason {
                NotificationAttentionReason::Waiting => ("needs input", "Input or approval needed"),
                NotificationAttentionReason::Done => ("finished", "Task complete"),
            };
            let title = format!("{} {action}", agent.as_deref().unwrap_or("Agent"));
            let body = location.unwrap_or_else(|| fallback.to_string());
            (title, body)
        }
        NotificationSource::TerminalBell => {
            let title = "Terminal needs attention".to_string();
            let body = match (location, terminal) {
                (Some(location), Some(terminal)) => format!("{location} \u{b7} {terminal}"),
                (Some(location), None) => location,
                (None, Some(terminal)) => terminal,
                (None, None) => "A terminal rang the bell".to_string(),
            };
            (title, body)
        }
        NotificationSource::MailArrival
        | NotificationSource::MailReminder
        | NotificationSource::MailSnooze => {
            let sender = clean_field(request.mail_sender.as_deref());
            let subject = clean_field(request.mail_subject.as_deref());
            let snippet = clean_field(request.mail_snippet.as_deref());
            let preview = request
                .mail_preview
                .as_deref()
                .map(str::trim)
                .unwrap_or("sender_subject");
            let prefix = match request.source {
                NotificationSource::MailReminder => "Reminder",
                NotificationSource::MailSnooze => "Snoozed email",
                _ => "New email",
            };
            match preview {
                "none" => (
                    prefix.to_string(),
                    "You have a message in Ferryx Mail".to_string(),
                ),
                "sender_only" => (
                    sender.unwrap_or_else(|| prefix.to_string()),
                    match request.source {
                        NotificationSource::MailReminder => "Email reminder due".to_string(),
                        NotificationSource::MailSnooze => "Snoozed email returned".to_string(),
                        _ => "New email received".to_string(),
                    },
                ),
                "full" => {
                    let title = sender.unwrap_or_else(|| prefix.to_string());
                    let body = match (subject, snippet) {
                        (Some(subj), Some(snip)) => format!("{subj} — {snip}"),
                        (Some(subj), None) => subj,
                        (None, Some(snip)) => snip,
                        (None, None) => prefix.to_string(),
                    };
                    (title, body)
                }
                _ => {
                    // Default: sender_subject
                    let title = match request.source {
                        NotificationSource::MailReminder => sender
                            .map(|s| format!("Reminder · {s}"))
                            .unwrap_or_else(|| "Email reminder".to_string()),
                        NotificationSource::MailSnooze => sender
                            .map(|s| format!("Snoozed · {s}"))
                            .unwrap_or_else(|| "Snoozed email".to_string()),
                        _ => sender.unwrap_or_else(|| "New email".to_string()),
                    };
                    let body = subject.unwrap_or_else(|| "(No subject)".to_string());
                    (title, body)
                }
            }
        }
        NotificationSource::RemoteMicrophone => (
            "Microphone in use".to_string(),
            format!(
                "{} is talking into Ferryx Microphone",
                agent.as_deref().unwrap_or("A remote desktop guest")
            ),
        ),
        NotificationSource::Test => (
            "Ferryx notifications are working".to_string(),
            "Test notification".to_string(),
        ),
    };

    NotificationContent {
        title: truncate_text(&title, MAX_TITLE_LEN),
        body: truncate_text(&body, MAX_BODY_LEN),
        sound: request.sound,
        target: request.target.clone(),
        navigation_target: None,
        stable_tag: None,
        attention_key: None,
        present_in_foreground: matches!(
            request.source,
            NotificationSource::Test | NotificationSource::RemoteMicrophone
        ),
    }
}

// ---------------------------------------------------------------------------
// Audio validation
// ---------------------------------------------------------------------------

/// Convert a frontend volume percentage to a linear gain.
///
/// Accepts `0..=100`; anything outside (including NaN) clamps into range so a
/// malformed setting can never produce a deafening or negative gain.
pub fn normalize_volume(percent: f32) -> f32 {
    if percent.is_nan() {
        return 0.0;
    }
    (percent / 100.0).clamp(0.0, 1.0)
}

/// True when the extension matches an enabled decoder.
pub fn is_supported_audio_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            let lower = ext.to_ascii_lowercase();
            SUPPORTED_AUDIO_EXTENSIONS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// Validate a custom sound path before any decoding is attempted.
///
/// Returns the canonicalized path so playback never follows a path that
/// changed between validation and open.
pub fn validate_audio_path(path: &Path) -> Result<PathBuf, PlaySoundReason> {
    if !is_supported_audio_extension(path) {
        return Err(PlaySoundReason::UnsupportedFormat);
    }

    let canonical = path.canonicalize().map_err(|_| PlaySoundReason::NotFound)?;

    let metadata = canonical
        .metadata()
        .map_err(|_| PlaySoundReason::NotFound)?;

    if !metadata.is_file() {
        return Err(PlaySoundReason::NotFound);
    }
    if metadata.len() > MAX_AUDIO_FILE_BYTES {
        return Err(PlaySoundReason::FileTooLarge);
    }

    Ok(canonical)
}

/// Display name for a picked file, falling back to the full path string.
pub fn audio_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

/// Build a picker result from a chosen path.
pub fn picked_audio_file(path: PathBuf) -> PickedAudioFile {
    let display_name = audio_display_name(&path);
    PickedAudioFile { path, display_name }
}

#[cfg(test)]
mod target_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn notification_target_uses_camel_case_frontend_ids() {
        let target = NotificationTarget {
            workspace_id: "ws-1".into(),
            session_id: "fe-session-7".into(),
            mail: None,
        };
        let wire = serde_json::to_value(&target).unwrap();
        assert_eq!(
            wire,
            json!({ "workspaceId": "ws-1", "sessionId": "fe-session-7" })
        );

        let decoded: NotificationTarget = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, target);
    }

    #[test]
    fn mail_notification_target_round_trips_and_formats_distinct_identifier() {
        let target = NotificationTarget {
            workspace_id: String::new(),
            session_id: String::new(),
            mail: Some(MailNotificationTarget {
                account_id: "acc-1".into(),
                email_id: "msg-42".into(),
            }),
        };
        let wire = serde_json::to_value(&target).unwrap();
        assert_eq!(
            wire["mail"],
            json!({ "accountId": "acc-1", "emailId": "msg-42" })
        );
        let decoded: NotificationTarget = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, target);
        assert_eq!(
            notification_identifier_for_target(&target),
            "ferryx.m.5:acc-1.msg-42"
        );
        assert_eq!(target.fence_key(), ("mail:acc-1".into(), "msg-42".into()));
    }

    #[test]
    fn format_notification_handles_mail_preview_modes() {
        let req = DispatchNotificationRequest {
            source: NotificationSource::MailArrival,
            mail_sender: Some("Alice <alice@example.com>".into()),
            mail_subject: Some("Q4 Plan".into()),
            mail_snippet: Some("Please review".into()),
            mail_preview: Some("none".into()),
            ..Default::default()
        };
        let hidden = format_notification(&req);
        assert_eq!(hidden.title, "New email");
        assert!(!hidden.body.contains("Q4"));

        let full = format_notification(&DispatchNotificationRequest {
            mail_preview: Some("full".into()),
            ..req.clone()
        });
        assert_eq!(full.title, "Alice <alice@example.com>");
        assert_eq!(full.body, "Q4 Plan — Please review");

        let sender_only = format_notification(&DispatchNotificationRequest {
            mail_preview: Some("sender_only".into()),
            ..req
        });
        assert_eq!(sender_only.title, "Alice <alice@example.com>");
        assert_eq!(sender_only.body, "New email received");
    }

    #[test]
    fn dispatch_request_target_defaults_to_none() {
        // A payload without `target` (test / id-less notifications) must not
        // carry a routing destination.
        let request: DispatchNotificationRequest = serde_json::from_value(json!({
            "source": "test"
        }))
        .unwrap();
        assert_eq!(request.target, None);
    }

    #[test]
    fn dispatch_request_parses_camel_case_target() {
        let request: DispatchNotificationRequest = serde_json::from_value(json!({
            "source": "agentTaskComplete",
            "target": { "workspaceId": "ws-9", "sessionId": "fe-42" }
        }))
        .unwrap();
        assert_eq!(
            request.target,
            Some(NotificationTarget {
                workspace_id: "ws-9".into(),
                session_id: "fe-42".into(),
                mail: None,
            })
        );
    }

    #[test]
    fn format_notification_carries_target_through() {
        let request = DispatchNotificationRequest {
            source: NotificationSource::AgentTaskComplete,
            agent_label: Some("Claude".into()),
            target: Some(NotificationTarget {
                workspace_id: "ws-3".into(),
                session_id: "fe-99".into(),
                mail: None,
            }),
            ..Default::default()
        };
        let content = format_notification(&request);
        assert_eq!(content.target, request.target);
    }

    #[test]
    fn format_notification_test_source_has_no_target() {
        let request = DispatchNotificationRequest {
            source: NotificationSource::Test,
            ..Default::default()
        };
        assert_eq!(format_notification(&request).target, None);
    }

    fn target_of(workspace_id: &str, session_id: &str) -> NotificationTarget {
        NotificationTarget {
            workspace_id: workspace_id.into(),
            session_id: session_id.into(),
            mail: None,
        }
    }

    #[test]
    fn notification_identifier_is_deterministic() {
        let first = notification_identifier_for_target(&target_of("ws-1", "fe-session-7"));
        let second = notification_identifier_for_target(&target_of("ws-1", "fe-session-7"));

        assert_eq!(first, second);
    }

    #[test]
    fn notification_identifier_keeps_dotted_ids_apart() {
        // Without the length prefix both pairs would render as "ferryx.s.a.b.c".
        assert_ne!(
            notification_identifier_for_target(&target_of("a.b", "c")),
            notification_identifier_for_target(&target_of("a", "b.c"))
        );
        assert_ne!(
            notification_identifier_for_target(&target_of("ws.1", "2")),
            notification_identifier_for_target(&target_of("ws", "1.2"))
        );
    }

    #[test]
    fn notification_identifier_keeps_empty_ids_apart() {
        let empty = notification_identifier_for_target(&target_of("", ""));
        let session_only = notification_identifier_for_target(&target_of("", "x"));
        let workspace_only = notification_identifier_for_target(&target_of("x", ""));

        assert_ne!(empty, session_only);
        assert_ne!(empty, workspace_only);
        assert_ne!(session_only, workspace_only);
    }

    #[test]
    fn chatty_prompt_and_prompt_action_round_trip() {
        assert_eq!(CHATTY_THRESHOLD, 10);
        assert_eq!(CHATTY_WINDOW_SECS, 60);

        let prompt = ChattyPrompt {
            session_id: "s1".into(),
            count: CHATTY_THRESHOLD,
            muted: false,
        };
        let wire = serde_json::to_value(&prompt).unwrap();
        assert_eq!(
            wire,
            json!({ "sessionId": "s1", "count": 10, "muted": false })
        );
        let decoded: ChattyPrompt = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, prompt);

        let action = ferryx_agent_control_proto::events::PromptAction::ToolApproval {
            tool_name: "bash".into(),
            summary: "Run cargo test".into(),
        };
        let request = DispatchNotificationRequest {
            source: NotificationSource::AgentTaskComplete,
            agent_label: Some("Claude".into()),
            prompt_action: Some(action.clone()),
            ..Default::default()
        };
        let req_wire = serde_json::to_value(&request).unwrap();
        let req_decoded: DispatchNotificationRequest = serde_json::from_value(req_wire).unwrap();
        assert_eq!(req_decoded.prompt_action, Some(action));

        let muted = DispatchNotificationResult::muted();
        assert!(!muted.submitted);
        assert!(muted.muted);
        assert!(muted.reason.is_none());
    }

    #[test]
    fn format_badge_label_handles_zero_and_positive_counts() {
        assert_eq!(format_badge_label(0), None);
        assert_eq!(format_badge_label(1), Some("1".to_string()));
        assert_eq!(format_badge_label(42), Some("42".to_string()));
        assert_eq!(format_badge_label(10_000), Some("10000".to_string()));
    }

    #[test]
    fn raw_aac_is_not_advertised_as_supported_audio_extension() {
        assert!(!SUPPORTED_AUDIO_EXTENSIONS.contains(&"aac"));
        assert!(!is_supported_audio_extension(Path::new("sound.aac")));
    }
}
