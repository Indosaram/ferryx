//! The mail pane's backend calls. Every call goes to the daemon-owned mail backend, so mail keeps
//! syncing with no window open and every window shares one store.

use std::sync::Arc;

use tauri::{AppHandle, Emitter, State};

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::ipc::{IpcError, IpcErrorCode};

/// The Tauri event carrying one `ferryx_mail::host::MailEvent`.
pub const MAIL_EVENT: &str = "mail://event";

/// Wire code of an attachment the app refuses to hand to the system opener.
pub const MAIL_ATTACHMENT_BLOCKED: &str = "MAIL_ATTACHMENT_BLOCKED";

/// Runs one mail UI method (`method` with its positional `args` array) in the daemon.
///
/// Refusals keep their wire code (`MAIL_UNKNOWN_METHOD`, `MAIL_FAILED`, `MAIL_UNAVAILABLE`,
/// `MAIL_OWNER_ONLY`, ...) and details. Each call runs on its own daemon connection, so a
/// two-minute SMTP send never holds up the app's other daemon requests, and a call the daemon
/// never received is retried once on a fresh connection.
#[tauri::command]
pub async fn cmd_mail_call(
    daemon_client: State<'_, Arc<DaemonClient>>,
    method: String,
    args: serde_json::Value,
) -> Result<serde_json::Value, IpcError> {
    match daemon_client
        .send_request_one_shot(DaemonRequest::Mail { method, args })
        .await?
    {
        DaemonResponse::MailOk { value } => Ok(value),
        DaemonResponse::Error {
            message,
            code: Some(code),
            details,
        } => {
            let mut error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
            error.details = details;
            Err(error)
        }
        DaemonResponse::Error {
            message,
            code: None,
            details,
        } => Err(codeless_mail_error(&daemon_client, message, details).await),
        _ => Err(IpcError::internal("Unexpected daemon mail response")),
    }
}

/// A refusal without a wire code. Every mail path of a daemon that serves mail answers with a
/// code, so a code-less answer is either a daemon that predates mail (it cannot parse the
/// request: upgrade required) or a generic daemon failure. The daemon's capabilities tell the
/// two apart; nothing is inferred from the message text.
async fn codeless_mail_error(
    daemon_client: &DaemonClient,
    message: String,
    details: Option<serde_json::Value>,
) -> IpcError {
    let serves_mail = match daemon_client
        .send_request_one_shot(DaemonRequest::GetCapabilities)
        .await
    {
        Ok(DaemonResponse::CapabilitiesOk { capabilities }) => Some(
            capabilities
                .iter()
                .any(|c| c == crate::daemon::mail_service::MAIL_CAPABILITY),
        ),
        _ => None,
    };
    mail_error_without_code(serves_mail, message, details)
}

/// [`codeless_mail_error`]'s decision: `serves_mail` is whether the daemon advertises
/// `mailV1` (`None`: its capabilities could not be read).
fn mail_error_without_code(
    serves_mail: Option<bool>,
    message: String,
    details: Option<serde_json::Value>,
) -> IpcError {
    let code = match serves_mail {
        Some(false) => IpcErrorCode::DaemonUpgradeRequired,
        Some(true) | None => IpcErrorCode::Custom("MAIL_FAILED".into()),
    };
    let mut error = IpcError::new(code, message);
    error.details = Some(details.unwrap_or_else(|| serde_json::json!({ "daemonCode": null })));
    error
}

/// `path` (an answer of the backend's `DownloadAttachment`) if it is a file inside the
/// attachment cache; the webview never hands an arbitrary path to the system opener.
fn cached_attachment(path: &str) -> Result<std::path::PathBuf, IpcError> {
    crate::daemon::mail_service::cached_attachment(path)
}

/// Extensions whose default handler runs code, installs something, or opens a page that can
/// script: the same list as `ui/src/mail/app/utils/attachmentSafety.ts` (keep them in step).
const DANGEROUS_EXTENSIONS: &[&str] = &[
    // Windows native executables and installers
    "exe",
    "scr",
    "com",
    "pif",
    "msi",
    "bat",
    "cmd",
    "lnk",
    "gadget",
    "url",
    "cpl",
    "msc",
    "scf",
    // Windows script hosts
    "ps1",
    "ps1xml",
    "psc1",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "ws",
    "wsh",
    "hta",
    "reg",
    // macOS native packages and scripts
    "app",
    "dmg",
    "pkg",
    "command",
    "workflow",
    "scpt",
    "applescript",
    "terminal",
    // Linux native packages and scripts
    "deb",
    "rpm",
    "appimage",
    "sh",
    "bash",
    "run",
    // Cross-platform runtimes
    "jar",
    "py",
    "pyw",
    // HTML-style content
    "html",
    "htm",
    // Disk images
    "iso",
    "img",
    // Office macro formats
    "docm",
    "dotm",
    "xlsm",
    "xltm",
    "xlam",
    "pptm",
    "potm",
    "ppam",
    "ppsm",
    // Windows packages and diagnostics
    "msix",
    "msixbundle",
    "appx",
    "appxbundle",
    "diagcab",
    "application",
    "appref-ms",
    "library-ms",
    "settingcontent-ms",
    "searchconnector-ms",
    "chm",
    "hlp",
    "xll",
    "one",
    "onepkg",
    "vhd",
    "vhdx",
    "mht",
    "mhtml",
    "svg",
    "xhtml",
    "shtml",
    "xht",
    // Linux desktop launchers
    "desktop",
    // macOS internet / file locations
    "webloc",
    "inetloc",
    "fileloc",
];

/// The first dangerous extension among every dotted segment of `file_name` (so
/// `invoice.pdf.exe` and `report.exe.pdf` both match), case-insensitively, with surrounding
/// whitespace, control characters and Windows' ignored trailing dots stripped.
fn dangerous_extension(file_name: &str) -> Option<String> {
    let trimmed =
        file_name.trim_end_matches(|c: char| c == '.' || c.is_whitespace() || c.is_control());
    trimmed.split('.').skip(1).find_map(|segment| {
        let segment = segment
            .trim_matches(|c: char| c.is_whitespace() || c.is_control())
            .to_ascii_lowercase();
        DANGEROUS_EXTENSIONS
            .contains(&segment.as_str())
            .then_some(segment)
    })
}

/// Opens a fetched attachment in the system's default app.
///
/// A file whose extension would run code when opened (see [`DANGEROUS_EXTENSIONS`]) is never
/// handed to the system opener, whatever the webview asked: the call fails with
/// `MAIL_ATTACHMENT_BLOCKED` (details `{ extension, saveInstead: true }`) and the UI offers
/// to save it to Downloads instead (`cmd_mail_save_attachment`).
#[tauri::command]
pub async fn cmd_mail_open_attachment(path: String) -> Result<(), IpcError> {
    crate::ipc::run_blocking(move || {
        let file = cached_attachment(&path)?;
        let name = file.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        if let Some(extension) = dangerous_extension(&name) {
            return Err(IpcError::new(
                IpcErrorCode::Custom(MAIL_ATTACHMENT_BLOCKED.into()),
                format!("Ferryx does not open .{extension} attachments directly; save it and open it yourself if you trust it"),
            )
            .with_details(serde_json::json!({ "extension": extension, "saveInstead": true })));
        }
        crate::ipc::browser::open_system_target(file.as_os_str())
    })
    .await
}

/// Copies a fetched attachment into the Downloads folder under a free name and returns where.
#[tauri::command]
pub async fn cmd_mail_save_attachment<R: tauri::Runtime>(
    app: AppHandle<R>,
    path: String,
    filename: String,
) -> Result<String, IpcError> {
    use tauri::Manager;
    let downloads = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir())
        .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
    crate::ipc::run_blocking(move || {
        let file = cached_attachment(&path)?;
        std::fs::create_dir_all(&downloads)
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
        let target =
            crate::browser::system::unique_download_path(&downloads, &filename, |p| p.exists());
        std::fs::copy(&file, &target)
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
        Ok(target.to_string_lossy().into_owned())
    })
    .await
}

/// Delay before the next subscription attempt after `failures` consecutive failed ones:
/// 1 s doubling to 30 s.
fn resubscribe_delay(failures: u32) -> std::time::Duration {
    let shift = failures.saturating_sub(1).min(5);
    std::time::Duration::from_secs(1u64 << shift).min(std::time::Duration::from_secs(30))
}

/// Read-only status of the local daemon mail store without creating `mail.db` or touching the
/// OS keystore.
#[tauri::command]
pub async fn cmd_mail_status(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<crate::daemon::mail_service::MailStatus, IpcError> {
    Ok(daemon_client
        .mail_status()
        .await?
        .unwrap_or(crate::daemon::mail_service::MailStatus {
            configured: false,
            opened: false,
        }))
}

/// Starts forwarding the daemon's mail events to every window as `mail://event`. Idempotent:
/// one forwarder runs per app for the app's life.
///
/// The forwarder re-subscribes by itself whenever the daemon stream ends (handover, daemon
/// restart, a failed subscription), backing off from 1 s to 30 s, so windows keep receiving
/// new mail without calling this again. After a re-subscription it emits
/// `accountsChanged` with an empty `accountId` ("everything may have changed"), so windows
/// reload what they missed while the stream was down.
///
/// The first call answers with the first subscription's outcome: `true` subscribed, `false`
/// the daemon predates the mail backend, or its error. The forwarder keeps retrying either way.
#[tauri::command]
pub async fn cmd_mail_watch<R: tauri::Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<bool, IpcError> {
    start_mail_watch(app, Arc::clone(daemon_client.inner()), false).await
}

/// Passive counterpart to [`cmd_mail_watch`]: starts the shared app-wide `mail://event`
/// forwarder at desktop startup without creating `mail.db` or prompting the OS keystore when Mail
/// has never been configured on this machine.
#[tauri::command]
pub async fn cmd_mail_watch_passive<R: tauri::Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<bool, IpcError> {
    start_mail_watch(app, Arc::clone(daemon_client.inner()), true).await
}

async fn start_mail_watch<R: tauri::Runtime>(
    app: AppHandle<R>,
    client: Arc<DaemonClient>,
    passive: bool,
) -> Result<bool, IpcError> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WATCHING: AtomicBool = AtomicBool::new(false);
    if WATCHING.swap(true, Ordering::SeqCst) {
        return Ok(true);
    }
    let (first_tx, first_rx) = tokio::sync::oneshot::channel::<Result<bool, IpcError>>();
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
        let mut first = Some(first_tx);
        let mut failures: u32 = 0;
        let mut subscribed_before = false;
        loop {
            let outcome = if passive {
                client.subscribe_mail_passive().await
            } else {
                client.subscribe_mail().await
            };
            let report = match &outcome {
                Ok(Some(_)) => Ok(true),
                Ok(None) => Ok(false),
                Err(error) => Err(error.clone()),
            };
            if let Some(first) = first.take() {
                let _ = first.send(report);
            }
            match outcome {
                Ok(Some(mut events)) => {
                    if subscribed_before {
                        let refresh = ferryx_mail::host::MailEvent::AccountsChanged {
                            account_id: String::new(),
                        };
                        if let Err(error) = app.emit(MAIL_EVENT, &refresh) {
                            tracing::debug!(%error, "mail refresh event was not emitted");
                        }
                    }
                    subscribed_before = true;
                    while let Some(event) = events.recv().await {
                        route_mail_event_to_attention(&app, &client, &event);
                        if let Err(error) = app.emit(MAIL_EVENT, &event) {
                            tracing::debug!(%error, "mail event was not emitted");
                        }
                    }
                    tracing::debug!("mail event stream ended; re-subscribing");
                    failures = 1;
                }
                Ok(None) => failures = failures.saturating_add(1).max(6),
                Err(error) => {
                    failures = failures.saturating_add(1);
                    tracing::debug!(%error, failures, "mail subscription failed; retrying");
                }
            }
            tokio::time::sleep(resubscribe_delay(failures)).await;
        }
    }));
    first_rx.await.unwrap_or_else(|_| {
        Err(IpcError::internal(
            "mail event forwarder ended before subscribing",
        ))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MailAttentionPrefs {
    desktop_notifications: bool,
    sound_enabled: bool,
    notification_preview: String,
}

impl Default for MailAttentionPrefs {
    fn default() -> Self {
        Self {
            desktop_notifications: true,
            sound_enabled: true,
            notification_preview: "sender_subject".to_string(),
        }
    }
}

fn parse_mail_attention_prefs(value: &serde_json::Value) -> MailAttentionPrefs {
    let ok = value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    if !ok {
        return MailAttentionPrefs::default();
    }
    let Some(result_json) = value.get("resultJson").and_then(|v| v.as_str()) else {
        return MailAttentionPrefs::default();
    };
    let Ok(raw) = serde_json::from_str::<serde_json::Value>(result_json) else {
        return MailAttentionPrefs::default();
    };
    let parsed_obj = match raw {
        serde_json::Value::String(inner) => serde_json::from_str::<serde_json::Value>(&inner).ok(),
        obj @ serde_json::Value::Object(_) => Some(obj),
        _ => None,
    };
    let Some(obj) = parsed_obj.and_then(|v| v.as_object().cloned()) else {
        return MailAttentionPrefs::default();
    };
    let preview = obj
        .get("notification_preview")
        .and_then(|v| v.as_str())
        .filter(|s| matches!(*s, "full" | "sender_subject" | "sender_only" | "none"))
        .unwrap_or("sender_subject")
        .to_string();
    MailAttentionPrefs {
        desktop_notifications: obj
            .get("desktop_notifications")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        sound_enabled: obj
            .get("sound_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        notification_preview: preview,
    }
}

async fn load_mail_attention_prefs(client: &DaemonClient) -> MailAttentionPrefs {
    let req = DaemonRequest::Mail {
        method: "GetAppSetting".to_string(),
        args: serde_json::json!(["mail_behavior_prefs"]),
    };
    match client.send_request_one_shot(req).await {
        Ok(DaemonResponse::MailOk { value }) => parse_mail_attention_prefs(&value),
        _ => MailAttentionPrefs::default(),
    }
}

async fn is_mail_thread_muted(client: &DaemonClient, account_id: &str, message_id: &str) -> bool {
    if message_id.trim().is_empty() {
        return false;
    }
    let ids_json = serde_json::to_string(&[message_id]).unwrap_or_else(|_| "[]".to_string());
    let req = DaemonRequest::Mail {
        method: "FilterMutedMessageIds".to_string(),
        args: serde_json::json!([account_id, ids_json]),
    };
    let Ok(DaemonResponse::MailOk { value }) = client.send_request_one_shot(req).await else {
        return false;
    };
    if !value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        return false;
    }
    let Some(result_json) = value.get("resultJson").and_then(|v| v.as_str()) else {
        return false;
    };
    serde_json::from_str::<Vec<serde_json::Value>>(result_json)
        .map(|unmuted| unmuted.is_empty())
        .unwrap_or(false)
}

fn route_mail_event_to_attention<R: tauri::Runtime>(
    app: &AppHandle<R>,
    client: &Arc<DaemonClient>,
    event: &ferryx_mail::host::MailEvent,
) {
    use ferryx_mail::host::MailEvent;
    use tauri::Manager;

    if app
        .try_state::<crate::notification::DesktopNotificationActor>()
        .is_none()
    {
        return;
    }

    match event {
        MailEvent::NewMail {
            account_id,
            email_id,
            message_id,
            sender,
            subject,
            ..
        } => {
            let app = app.clone();
            let client = Arc::clone(client);
            let account_id = account_id.clone();
            let email_id = email_id.clone();
            let message_id = message_id.clone();
            let sender = sender.clone();
            let subject = subject.clone();
            tauri::async_runtime::spawn(async move {
                let prefs = load_mail_attention_prefs(&client).await;
                if !prefs.desktop_notifications {
                    return;
                }
                if is_mail_thread_muted(&client, &account_id, &message_id).await {
                    return;
                }
                let Some(actor) = app.try_state::<crate::notification::DesktopNotificationActor>()
                else {
                    return;
                };
                let sound = if prefs.sound_enabled {
                    crate::notification::NotificationSound::System
                } else {
                    crate::notification::NotificationSound::Silent
                };
                let formatted = crate::notification::format_notification(
                    &crate::notification::DispatchNotificationRequest {
                        source: crate::notification::NotificationSource::MailArrival,
                        sound,
                        mail_sender: Some(sender),
                        mail_subject: Some(subject),
                        mail_preview: Some(prefs.notification_preview),
                        ..Default::default()
                    },
                );
                actor
                    .submit_mail_alert(
                        account_id,
                        email_id,
                        formatted.title,
                        formatted.body,
                        Some(sound),
                    )
                    .await;
            });
        }
        MailEvent::Scheduler {
            event: sched_event,
            item_id,
            account_id,
            email_id,
            ..
        } if sched_event == "reminderTriggered" || sched_event == "snoozeTriggered" => {
            let source = if sched_event == "reminderTriggered" {
                crate::notification::NotificationSource::MailReminder
            } else {
                crate::notification::NotificationSource::MailSnooze
            };
            let resolved_account = account_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("default")
                .to_string();
            let resolved_email = email_id.clone().unwrap_or_else(|| item_id.clone());
            if resolved_email.trim().is_empty() {
                return;
            }
            let reminder_episode = format!("{sched_event}:{item_id}");
            let app = app.clone();
            let client = Arc::clone(client);
            tauri::async_runtime::spawn(async move {
                let prefs = load_mail_attention_prefs(&client).await;
                if !prefs.desktop_notifications {
                    return;
                }
                let Some(actor) = app.try_state::<crate::notification::DesktopNotificationActor>()
                else {
                    return;
                };
                let sound = if prefs.sound_enabled {
                    crate::notification::NotificationSound::System
                } else {
                    crate::notification::NotificationSound::Silent
                };
                let formatted = crate::notification::format_notification(
                    &crate::notification::DispatchNotificationRequest {
                        source,
                        sound,
                        mail_preview: Some(prefs.notification_preview),
                        ..Default::default()
                    },
                );
                actor
                    .submit_mail_reminder(
                        resolved_account,
                        resolved_email,
                        reminder_episode,
                        formatted.title,
                        formatted.body,
                        Some(sound),
                    )
                    .await;
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_and_scriptable_attachments_are_never_opened() {
        for name in [
            "a1b2_invoice.exe",
            "a1b2_Invoice.PDF.EXE",
            "a1b2_report.exe.pdf",
            "a1b2_setup.msi ",
            "a1b2_run.sh.",
            "a1b2_launcher.desktop",
            "a1b2_help.chm",
            "a1b2_addin.xll",
            "a1b2_notes.one",
            "a1b2_deploy.application",
            "a1b2_x.appref-ms",
            "a1b2_x.library-ms",
            "a1b2_x.settingcontent-ms",
            "a1b2_logo.svg",
            "a1b2_page.xhtml",
            "a1b2_archive.mht",
            "a1b2_site.webloc",
            "a1b2_site.inetloc",
            "a1b2_file.fileloc",
            "a1b2_tool.command",
        ] {
            assert!(
                dangerous_extension(name).is_some(),
                "{name} must be blocked"
            );
        }
        for name in [
            "a1b2_report.pdf",
            "a1b2_photo.jpeg",
            "a1b2_notes.txt",
            "a1b2_noextension",
            "a1b2_data.csv",
        ] {
            assert_eq!(dangerous_extension(name), None, "{name} opens normally");
        }
        assert_eq!(
            dangerous_extension("a1b2_Invoice.PDF.EXE").as_deref(),
            Some("exe")
        );
    }

    #[test]
    fn the_rust_list_mirrors_the_ui_list() {
        let ui = include_str!("../../../ui/src/mail/app/utils/attachmentSafety.ts");
        let start = ui.find("DANGEROUS_EXTENSIONS").expect("ui list");
        let end = start + ui[start..].find("]);").expect("ui list end");
        let ui_extensions: std::collections::BTreeSet<String> = ui[start..end]
            .split('"')
            .skip(1)
            .step_by(2)
            .map(|quoted| quoted.trim_start_matches('.').to_owned())
            .collect();
        let rust: std::collections::BTreeSet<String> = DANGEROUS_EXTENSIONS
            .iter()
            .map(|ext| (*ext).to_owned())
            .collect();
        assert_eq!(rust, ui_extensions, "keep the two attachment lists in step");
    }

    #[test]
    fn a_codeless_refusal_is_an_upgrade_only_when_the_daemon_lacks_mail() {
        let old = mail_error_without_code(Some(false), "Malformed request".into(), None);
        assert_eq!(old.code, IpcErrorCode::DaemonUpgradeRequired);
        let current = mail_error_without_code(Some(true), "boom".into(), None);
        assert_eq!(current.code.to_string(), "MAIL_FAILED");
        assert!(current.details.is_some());
        let unknown =
            mail_error_without_code(None, "boom".into(), Some(serde_json::json!({"x": 1})));
        assert_eq!(unknown.code.to_string(), "MAIL_FAILED");
        assert_eq!(unknown.details, Some(serde_json::json!({"x": 1})));
    }

    #[test]
    fn resubscription_backs_off_from_one_second_to_thirty() {
        assert_eq!(resubscribe_delay(0), std::time::Duration::from_secs(1));
        assert_eq!(resubscribe_delay(1), std::time::Duration::from_secs(1));
        assert_eq!(resubscribe_delay(2), std::time::Duration::from_secs(2));
        assert_eq!(resubscribe_delay(5), std::time::Duration::from_secs(16));
        assert_eq!(resubscribe_delay(6), std::time::Duration::from_secs(30));
        assert_eq!(
            resubscribe_delay(u32::MAX),
            std::time::Duration::from_secs(30)
        );
    }
}
