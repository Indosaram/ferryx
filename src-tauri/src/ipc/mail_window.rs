//! Native Tauri popout windows (`mail-*`) for Mail Reader and Compose.
//!
//! Kept strictly separate from workspace windows (`main`, `ws-*`):
//! - Labels always start with [`MAIL_POPOUT_PREFIX`] (`mail-`), so `WindowRegistry`,
//!   `windows.json`, native terminal focus, and `tauri_plugin_window_state` never touch them.
//! - Compose initialization payloads are staged in [`PendingMailComposeInit`] before the
//!   window is built and pulled once on mount (`cmd_mail_popout_take_init`), eliminating
//!   cross-window timing races.

use std::collections::HashMap;
use std::path::PathBuf;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime, State, WebviewUrl, WebviewWindowBuilder, Window};

use crate::ipc::{IpcError, IpcErrorCode};

pub const MAIL_POPOUT_PREFIX: &str = "mail-";
const MAX_LABEL_LEN: usize = 96;
const MIN_WIDTH: f64 = 480.0;
const MIN_HEIGHT: f64 = 420.0;
const MAX_WIDTH: f64 = 2200.0;
const MAX_HEIGHT: f64 = 1600.0;
const DEFAULT_WIDTH: f64 = 900.0;
const DEFAULT_HEIGHT: f64 = 700.0;

const ALLOWED_QUERY_KEYS: &[&str] = &["popout", "mode", "emailId", "accountId", "window"];

/// True for a `mail-*` popout label with a bounded, Tauri-safe suffix.
pub fn is_mail_popout_label(label: &str) -> bool {
    if label.len() > MAX_LABEL_LEN {
        return false;
    }
    label
        .strip_prefix(MAIL_POPOUT_PREFIX)
        .is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

/// Validates and normalizes the query string passed to `index.html?<query>`.
///
/// Rejects path traversal, scheme prefixes, fragments, newlines, and unknown keys so a
/// popout request can only open the app's own `?popout=1` mail view.
pub fn sanitize_popout_query(raw: &str) -> Result<String, IpcError> {
    let trimmed = raw.trim().trim_start_matches('?');
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.contains(['\r', '\n', '#', '?', '\\'])
        || trimmed.contains("..")
        || trimmed.starts_with('/')
    {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "invalid mail popout query string",
        ));
    }
    let mut has_popout = false;
    let mut pairs = Vec::new();
    for segment in trimmed.split('&') {
        if segment.is_empty() {
            continue;
        }
        let Some((key, value)) = segment.split_once('=') else {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "malformed mail popout query parameter",
            ));
        };
        if !ALLOWED_QUERY_KEYS.contains(&key) {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("unsupported mail popout query key: {key}"),
            ));
        }
        if value.contains([':', '/', '\\', ' ']) {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("invalid characters in mail popout parameter {key}"),
            ));
        }
        if key == "popout" {
            has_popout = value == "1" || value == "true";
        }
        if key == "window" {
            // Authoritatively appended from `request.label` in `cmd_mail_popout_open`.
            continue;
        }
        pairs.push(format!("{key}={value}"));
    }
    if !has_popout {
        pairs.push("popout=1".to_string());
    }
    Ok(pairs.join("&"))
}

fn clamp_dimension(value: Option<f64>, default: f64, min: f64, max: f64) -> f64 {
    match value {
        Some(v) if v.is_finite() => v.clamp(min, max),
        _ => default,
    }
}

/// Race-free staging store for compose popout initialization payloads, keyed by `mail-*` label.
#[derive(Default)]
pub struct PendingMailComposeInit {
    payloads: Mutex<HashMap<String, serde_json::Value>>,
}

impl PendingMailComposeInit {
    pub fn insert(&self, label: String, payload: serde_json::Value) {
        self.payloads.lock().insert(label, payload);
    }

    pub fn take(&self, label: &str) -> Option<serde_json::Value> {
        self.payloads.lock().remove(label)
    }

    pub fn forget(&self, label: &str) {
        self.payloads.lock().remove(label);
    }
}

/// Cleanup hook invoked from `WindowEvent::Destroyed`.
pub fn note_mail_popout_destroyed<R: Runtime>(window: &Window<R>) {
    let label = window.label();
    if !is_mail_popout_label(label) {
        return;
    }
    if let Some(pending) = window.app_handle().try_state::<PendingMailComposeInit>() {
        pending.forget(label);
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailPopoutOpenRequest {
    pub label: String,
    pub query: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub width: Option<f64>,
    #[serde(default)]
    pub height: Option<f64>,
    #[serde(default)]
    pub init_payload: Option<serde_json::Value>,
}

/// Opens a new `mail-*` popout window, or focuses an existing one with the same label.
/// Returns `true` when a new window was created, `false` when an existing window was focused.
#[tauri::command]
pub async fn cmd_mail_popout_open<R: Runtime>(
    app: AppHandle<R>,
    pending_init: State<'_, PendingMailComposeInit>,
    request: MailPopoutOpenRequest,
) -> Result<bool, IpcError> {
    if !is_mail_popout_label(&request.label) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("{} is not a valid mail-* popout label", request.label),
        ));
    }
    let query = sanitize_popout_query(&request.query)?;

    if let Some(existing) = app.get_webview_window(&request.label) {
        if let Some(payload) = request.init_payload {
            pending_init.insert(request.label.clone(), payload);
        }
        let _ = existing.unminimize();
        let _ = existing.set_focus();
        return Ok(false);
    }

    if let Some(payload) = request.init_payload {
        pending_init.insert(request.label.clone(), payload);
    }

    let width = clamp_dimension(request.width, DEFAULT_WIDTH, MIN_WIDTH, MAX_WIDTH);
    let height = clamp_dimension(request.height, DEFAULT_HEIGHT, MIN_HEIGHT, MAX_HEIGHT);
    let title = if request.title.trim().is_empty() {
        "Ferryx Mail".to_string()
    } else {
        request.title.trim().chars().take(120).collect()
    };

    let url = WebviewUrl::App(PathBuf::from(format!(
        "index.html?{query}&window={}",
        request.label
    )));
    let builder = WebviewWindowBuilder::new(&app, &request.label, url)
        .title(&title)
        .inner_size(width, height)
        .min_inner_size(MIN_WIDTH, MIN_HEIGHT)
        .resizable(true)
        .fullscreen(false)
        .center();

    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true);

    if let Err(error) = builder.build() {
        pending_init.forget(&request.label);
        return Err(IpcError::internal(format!(
            "Could not create mail popout window {}: {error}",
            request.label
        )));
    }

    Ok(true)
}

/// Atomically takes the staged compose initialization payload for `label`, if any.
#[tauri::command]
pub async fn cmd_mail_popout_take_init(
    pending_init: State<'_, PendingMailComposeInit>,
    label: String,
) -> Result<Option<serde_json::Value>, IpcError> {
    if !is_mail_popout_label(&label) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("{label} is not a valid mail-* popout label"),
        ));
    }
    Ok(pending_init.take(&label))
}

/// Closes a `mail-*` popout window if open and clears any staged init payload.
#[tauri::command]
pub async fn cmd_mail_popout_close<R: Runtime>(
    app: AppHandle<R>,
    pending_init: State<'_, PendingMailComposeInit>,
    label: String,
) -> Result<(), IpcError> {
    if !is_mail_popout_label(&label) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("{label} is not a valid mail-* popout label"),
        ));
    }
    pending_init.forget(&label);
    if let Some(window) = app.get_webview_window(&label) {
        let _ = window.close();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mail_popout_label_validation_rejects_non_mail_and_invalid_chars() {
        assert!(is_mail_popout_label("mail-reader-abc_123"));
        assert!(is_mail_popout_label("mail-compose-1734000000"));
        assert!(!is_mail_popout_label("mail-"));
        assert!(!is_mail_popout_label("ws-123"));
        assert!(!is_mail_popout_label("main"));
        assert!(!is_mail_popout_label("mail-bad/path"));
        assert!(!is_mail_popout_label("mail-bad space"));
        let too_long = format!("mail-{}", "a".repeat(100));
        assert!(!is_mail_popout_label(&too_long));
    }

    #[test]
    fn sanitize_popout_query_accepts_reader_and_compose_and_rejects_injection() {
        assert_eq!(
            sanitize_popout_query("emailId=msg-123&popout=1").unwrap(),
            "emailId=msg-123&popout=1"
        );
        assert_eq!(
            sanitize_popout_query("mode=compose").unwrap(),
            "mode=compose&popout=1"
        );
        assert!(sanitize_popout_query("").is_err());
        assert!(sanitize_popout_query("emailId=../etc/passwd&popout=1").is_err());
        assert!(sanitize_popout_query("evil=https://example.com&popout=1").is_err());
        assert!(sanitize_popout_query("emailId=a&popout=1#frag").is_err());
        assert!(sanitize_popout_query("emailId=javascript:alert(1)&popout=1").is_err());
    }

    #[test]
    fn pending_compose_init_stages_takes_once_and_forgets() {
        let store = PendingMailComposeInit::default();
        store.insert(
            "mail-compose-1".into(),
            serde_json::json!({ "to": "a@b.com" }),
        );
        assert_eq!(
            store.take("mail-compose-1"),
            Some(serde_json::json!({ "to": "a@b.com" }))
        );
        assert_eq!(store.take("mail-compose-1"), None);

        store.insert(
            "mail-compose-2".into(),
            serde_json::json!({ "to": "c@d.com" }),
        );
        store.forget("mail-compose-2");
        assert_eq!(store.take("mail-compose-2"), None);
    }
}
