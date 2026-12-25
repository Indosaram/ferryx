//! Minimal desktop attention & notification IPC commands.
//!
//! All state transitions, timers, OS banner submission/withdrawal, audio
//! playback, and Dock/Tray badge mutations are delegated to
//! [`crate::notification::DesktopNotificationActor`].

use crate::ipc::{run_blocking, IpcError};
use crate::notification::{
    open_system_notification_settings, open_system_notification_settings_with_launcher,
    picked_audio_file, query_fresh_permission_status, DesktopNotificationActor,
    DispatchNotificationRequest, NotificationPermissionRequestDto, NotificationPermissionStatusDto,
    NotificationProbeResult, NotificationSound, NotificationSource, OpenSystemSettingsResult,
    PickedAudioFile, PlaySoundResult, SUPPORTED_AUDIO_EXTENSIONS,
};
use ferryx_notify::{
    AttentionAction, AttentionInput, AttentionKey, AttentionSnapshot, NavigationTarget,
    NotificationDiagnostics, NotificationSettings, SystemNoticeKind,
};
use serde::Deserialize;
use std::path::PathBuf;
use tauri::{AppHandle, Runtime, State};
use tauri_plugin_dialog::DialogExt;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObserveAttentionArgs {
    #[serde(default)]
    pub window_label: Option<String>,
    pub activity_mode: String,
    #[serde(default)]
    pub active_session_ref: Option<String>,
    #[serde(default)]
    pub interacted_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum LocalAttentionInput {
    #[serde(rename_all = "camelCase")]
    MailAlert {
        account_id: String,
        email_id: String,
        #[serde(default)]
        source: Option<NotificationSource>,
        #[serde(default)]
        sender: Option<String>,
        #[serde(default)]
        subject: Option<String>,
        #[serde(default)]
        snippet: Option<String>,
        #[serde(default)]
        preview: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        sound: Option<NotificationSound>,
    },
    #[serde(rename_all = "camelCase")]
    MailClear {
        account_id: String,
        email_id: String,
    },
    #[serde(rename_all = "camelCase")]
    SystemNotice {
        kind: SystemNoticeKind,
        id: String,
        title: String,
        body: String,
        #[serde(default)]
        target: Option<NavigationTarget>,
    },
    #[serde(rename_all = "camelCase")]
    BrowserPage {
        origin: String,
        #[serde(default)]
        tag: Option<String>,
        title: String,
        body: String,
    },
}

#[tauri::command]
pub async fn cmd_attention_get_snapshot(
    actor: State<'_, DesktopNotificationActor>,
) -> Result<AttentionSnapshot, IpcError> {
    Ok(actor.get_snapshot().await)
}

#[tauri::command]
pub async fn cmd_attention_observe<R: Runtime>(
    actor: State<'_, DesktopNotificationActor>,
    window: tauri::Window<R>,
    args: ObserveAttentionArgs,
) -> Result<(), IpcError> {
    let label = args
        .window_label
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| window.label().to_string());
    actor
        .observe(
            label,
            args.activity_mode,
            args.active_session_ref,
            args.interacted_at_ms,
        )
        .await;
    Ok(())
}

#[tauri::command]
pub async fn cmd_attention_action(
    actor: State<'_, DesktopNotificationActor>,
    action: AttentionAction,
) -> Result<(), IpcError> {
    actor.dispatch_action(action).await;
    Ok(())
}

#[tauri::command]
pub async fn cmd_attention_submit_local(
    actor: State<'_, DesktopNotificationActor>,
    input: LocalAttentionInput,
) -> Result<(), IpcError> {
    match input {
        LocalAttentionInput::MailAlert {
            account_id,
            email_id,
            source,
            sender,
            subject,
            snippet,
            preview,
            title,
            body,
            sound,
        } => {
            let (resolved_title, resolved_body) = match (title, body) {
                (Some(t), Some(b)) if !t.trim().is_empty() => (t, b),
                _ => {
                    let formatted =
                        crate::notification::format_notification(&DispatchNotificationRequest {
                            source: source.unwrap_or(NotificationSource::MailArrival),
                            sound: sound.unwrap_or(NotificationSound::System),
                            mail_sender: sender,
                            mail_subject: subject,
                            mail_snippet: snippet,
                            mail_preview: preview,
                            ..Default::default()
                        });
                    (formatted.title, formatted.body)
                }
            };
            actor
                .submit_mail_alert(account_id, email_id, resolved_title, resolved_body, sound)
                .await;
        }
        LocalAttentionInput::MailClear {
            account_id,
            email_id,
        } => {
            actor
                .submit_input(AttentionInput::RemoveItem {
                    key: AttentionKey::Mail {
                        account_id,
                        email_id,
                    },
                })
                .await;
        }
        LocalAttentionInput::SystemNotice {
            kind,
            id,
            title,
            body,
            target,
        } => {
            actor.submit_system_notice(kind, id, title, body, target);
        }
        LocalAttentionInput::BrowserPage {
            origin,
            tag,
            title,
            body,
        } => {
            actor.submit_browser_page(origin, tag, title, body);
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn cmd_attention_navigation_ready<R: Runtime>(
    app: AppHandle<R>,
    window: tauri::Window<R>,
) -> Result<(), IpcError> {
    crate::window_registry::mark_window_navigation_ready(&app, window.label());
    Ok(())
}

#[tauri::command]
pub async fn cmd_notification_settings_get(
    actor: State<'_, DesktopNotificationActor>,
) -> Result<NotificationSettings, IpcError> {
    Ok(actor.get_settings().await)
}

#[tauri::command]
pub async fn cmd_notification_settings_set(
    actor: State<'_, DesktopNotificationActor>,
    settings: NotificationSettings,
) -> Result<NotificationSettings, IpcError> {
    actor
        .set_settings(settings)
        .await
        .map_err(IpcError::internal)
}

#[tauri::command]
pub async fn cmd_notification_get_permission_status(
) -> Result<NotificationPermissionStatusDto, IpcError> {
    run_blocking(|| Ok(query_fresh_permission_status())).await
}

#[cfg(target_os = "macos")]
struct AppMainThread<R: Runtime>(AppHandle<R>);

#[cfg(target_os = "macos")]
impl<R: Runtime> crate::notification::MainThreadScheduler for AppMainThread<R> {
    fn schedule(&self, work: Box<dyn FnOnce() + Send>) {
        let _ = self.0.run_on_main_thread(work);
    }
}

#[tauri::command]
pub async fn cmd_notification_request_permission<R: Runtime>(
    app: AppHandle<R>,
) -> Result<NotificationPermissionRequestDto, IpcError> {
    #[cfg(target_os = "macos")]
    {
        let scheduler = AppMainThread(app);
        run_blocking(move || {
            let (granted, error) = crate::notification::request_authorization_with(
                &scheduler,
                crate::notification::permission::macos::begin_authorization_request,
                crate::notification::permission::authorization_wait(),
            );
            let status = query_fresh_permission_status();
            Ok(NotificationPermissionRequestDto {
                granted,
                status,
                error,
            })
        })
        .await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        run_blocking(|| Ok(crate::notification::DesktopFallbackPermissionProvider.request_result()))
            .await
    }
}

#[tauri::command]
pub async fn cmd_notification_probe_delivery(
    actor: State<'_, DesktopNotificationActor>,
    send_test: Option<bool>,
    sound: Option<NotificationSound>,
) -> Result<NotificationProbeResult, IpcError> {
    Ok(actor
        .probe_delivery(send_test.unwrap_or(false), sound.unwrap_or_default())
        .await)
}

#[tauri::command]
pub async fn cmd_notification_open_system_settings() -> Result<OpenSystemSettingsResult, IpcError> {
    run_blocking(|| Ok(open_system_notification_settings())).await
}

pub async fn cmd_notification_open_system_settings_with_launcher(
    launch: impl FnOnce(&str, &[&str]) -> bool + Send + 'static,
) -> Result<OpenSystemSettingsResult, IpcError> {
    run_blocking(|| Ok(open_system_notification_settings_with_launcher(launch))).await
}

#[tauri::command]
pub async fn cmd_notification_play_sound(
    actor: State<'_, DesktopNotificationActor>,
    path: PathBuf,
    volume: Option<f32>,
    force: Option<bool>,
) -> Result<PlaySoundResult, IpcError> {
    Ok(actor.play_sound(path, volume, force).await)
}

#[tauri::command]
pub async fn cmd_notification_pick_audio<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Option<PickedAudioFile>, IpcError> {
    let (tx, rx) = tokio::sync::oneshot::channel();

    app.dialog()
        .file()
        .add_filter("Audio", SUPPORTED_AUDIO_EXTENSIONS)
        .pick_file(move |selected| {
            let _ = tx.send(selected);
        });

    let selected = rx
        .await
        .map_err(|_| IpcError::internal("audio file dialog closed unexpectedly"))?;

    let Some(selected) = selected else {
        return Ok(None);
    };

    let path = selected
        .into_path()
        .map_err(|error| IpcError::internal(format!("invalid audio selection: {error}")))?;

    Ok(Some(picked_audio_file(path)))
}

#[tauri::command]
pub async fn cmd_notification_diagnostics(
    actor: State<'_, DesktopNotificationActor>,
) -> Result<NotificationDiagnostics, IpcError> {
    Ok(actor.get_diagnostics().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::{
        is_supported_audio_extension, NotificationActivations, NotificationAuthorization,
        NotificationPlatform, NotificationProbeOutcome, PlaySoundReason,
    };
    use std::sync::Arc;
    use tauri::Manager;

    fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_builder()
            .manage(crate::window_registry::WindowRegistry::default())
            .manage(crate::window_registry::AttentionNavigationQueue::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let activations = Arc::new(NotificationActivations::new());
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            None,
            activations,
            None,
            None,
        );
        app.manage(actor);
        app
    }

    #[tokio::test]
    async fn play_sound_command_reports_missing_file_without_erroring() {
        let app = mock_app();
        let actor = app.state::<DesktopNotificationActor>();

        let result = cmd_notification_play_sound(
            actor,
            PathBuf::from("/nonexistent/ferryx-ding.wav"),
            Some(80.0),
            Some(true),
        )
        .await
        .expect("command must resolve");

        assert!(!result.played);
        assert_eq!(result.reason, Some(PlaySoundReason::NotFound));
    }

    #[tokio::test]
    async fn play_sound_command_rejects_unsupported_formats() {
        let app = mock_app();
        let actor = app.state::<DesktopNotificationActor>();
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("payload.sh");
        std::fs::write(&path, b"#!/bin/sh\necho nope").expect("write file");

        let result = cmd_notification_play_sound(actor, path, Some(50.0), Some(true))
            .await
            .expect("command resolves");

        assert_eq!(result.reason, Some(PlaySoundReason::UnsupportedFormat));
    }

    #[tokio::test]
    async fn attention_commands_round_trip_snapshot_and_settings() {
        let app = mock_app();
        let actor = app.state::<DesktopNotificationActor>();

        let mut settings = cmd_notification_settings_get(actor.clone()).await.unwrap();
        settings.include_mail_in_dock_badge = true;
        let updated = cmd_notification_settings_set(actor.clone(), settings)
            .await
            .unwrap();
        assert!(updated.include_mail_in_dock_badge);

        cmd_attention_submit_local(
            actor.clone(),
            LocalAttentionInput::MailAlert {
                account_id: "acc-1".into(),
                email_id: "msg-7".into(),
                source: None,
                sender: Some("Alice".into()),
                subject: Some("Build green".into()),
                snippet: None,
                preview: None,
                title: None,
                body: None,
                sound: Some(NotificationSound::Silent),
            },
        )
        .await
        .unwrap();

        let snap = cmd_attention_get_snapshot(actor.clone()).await.unwrap();
        assert_eq!(snap.counts.mail_badge, 1);
        assert_eq!(snap.counts.dock_badge, 1);

        cmd_attention_action(actor.clone(), AttentionAction::AcknowledgeAll)
            .await
            .unwrap();
        let cleared = cmd_attention_get_snapshot(actor.clone()).await.unwrap();
        assert_eq!(cleared.counts.dock_badge, 0);

        let diag = cmd_notification_diagnostics(actor).await.unwrap();
        assert!(diag.gui_snapshot_present);
    }

    #[tokio::test]
    async fn open_system_settings_command_returns_a_structured_result() {
        let result = cmd_notification_open_system_settings_with_launcher(|_program, _args| true)
            .await
            .expect("command resolves");

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            assert!(!result.opened);
            assert_eq!(result.reason.as_deref(), Some("unsupported"));
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            assert!(result.opened);
            assert!(result.reason.is_none());
        }
    }

    #[test]
    fn permission_and_probe_dtos_round_trip() {
        let status = NotificationPermissionStatusDto {
            platform: NotificationPlatform::Macos,
            supported: true,
            authorization: NotificationAuthorization::Denied,
            alerts_enabled: Some(false),
            sounds_enabled: Some(true),
            badges_enabled: Some(true),
            requested: true,
            authoritative: true,
            can_open_settings: true,
        };
        let encoded = serde_json::to_string(&status).unwrap();
        let decoded: NotificationPermissionStatusDto = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, status);

        let probe = NotificationProbeResult {
            outcome: NotificationProbeOutcome::Submitted,
            status: NotificationPermissionStatusDto::non_authoritative(
                NotificationPlatform::Linux,
                false,
            ),
            test_submitted: true,
        };
        let encoded_probe = serde_json::to_string(&probe).unwrap();
        let decoded_probe: NotificationProbeResult = serde_json::from_str(&encoded_probe).unwrap();
        assert_eq!(decoded_probe, probe);
    }

    #[test]
    fn picker_filters_only_offer_decodable_formats() {
        for extension in SUPPORTED_AUDIO_EXTENSIONS {
            assert!(
                is_supported_audio_extension(std::path::Path::new(&format!("sound.{extension}"))),
                "picker filter offers undecodable extension: {extension}"
            );
        }
    }
}
