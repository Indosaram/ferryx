//! Global summon hotkey over `tauri-plugin-global-shortcut`.
//!
//! [`apply_summon_hotkey`] never panics and never fails app startup: every refusal comes back
//! as a typed [`HotkeyRegistrationStatus`] that Settings shows as a status line. Pressing the
//! hotkey reveals the main window through the same idempotent path as the tray.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_global_shortcut::{GlobalShortcut, Shortcut, ShortcutState};

/// Wayland compositors do not let clients grab global keys.
pub const CODE_WAYLAND_UNSUPPORTED: &str = "WAYLAND_GLOBAL_SHORTCUT_UNSUPPORTED";
pub const CODE_INVALID_ACCELERATOR: &str = "INVALID_ACCELERATOR";
/// The plugin is not registered on the app (startup wiring has not run).
pub const CODE_PLUGIN_UNAVAILABLE: &str = "GLOBAL_SHORTCUT_PLUGIN_UNAVAILABLE";
/// The registration could not reach the main thread.
pub const CODE_MAIN_THREAD_UNAVAILABLE: &str = "GLOBAL_SHORTCUT_MAIN_THREAD_UNAVAILABLE";
pub const CODE_REGISTER_FAILED: &str = "GLOBAL_SHORTCUT_REGISTER_FAILED";

const MAX_MESSAGE_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum HotkeyRegistrationStatus {
    Registered { accelerator: String },
    Unbound,
    Unavailable { code: String, message: String },
    Conflict { accelerator: String },
}

impl HotkeyRegistrationStatus {
    fn unavailable(code: &str, message: impl AsRef<str>) -> Self {
        Self::Unavailable {
            code: code.to_string(),
            message: sanitize_message(message.as_ref()),
        }
    }
}

/// The accelerator this app currently holds, if any.
#[derive(Default)]
struct SummonHotkeyState(Mutex<Option<Shortcut>>);

/// True when the session is Wayland. `env` is injected so the check is testable.
pub fn is_wayland_session(env: impl Fn(&str) -> Option<String>) -> bool {
    let wayland_display = env("WAYLAND_DISPLAY").is_some_and(|value| !value.trim().is_empty());
    let session_is_wayland =
        env("XDG_SESSION_TYPE").is_some_and(|value| value.trim().eq_ignore_ascii_case("wayland"));
    wayland_display || session_is_wayland
}

/// Maps a plugin registration error to a status.
///
/// The plugin flattens `global_hotkey::Error` into a display string, so the conflict cases are
/// recognised by that crate's fixed message prefixes: `AlreadyRegistered` (Windows
/// `ERROR_HOTKEY_ALREADY_REGISTERED`, X11 `BadAccess`) and macOS `RegisterEventHotKey` failing,
/// which happens when another app holds the combination.
pub fn classify_register_error(
    accelerator: &str,
    error: &tauri_plugin_global_shortcut::Error,
) -> HotkeyRegistrationStatus {
    use tauri_plugin_global_shortcut::Error;
    match error {
        Error::GlobalHotkey(message) => classify_hotkey_message(accelerator, message),
        Error::Tauri(_) | Error::RecvError(_) => {
            HotkeyRegistrationStatus::unavailable(CODE_MAIN_THREAD_UNAVAILABLE, error.to_string())
        }
        _ => HotkeyRegistrationStatus::unavailable(CODE_REGISTER_FAILED, error.to_string()),
    }
}

fn classify_hotkey_message(accelerator: &str, message: &str) -> HotkeyRegistrationStatus {
    const CONFLICT_PREFIXES: [&str; 2] = [
        "HotKey already registered",
        "Unable to register hotkey: RegisterEventHotKey failed",
    ];
    if CONFLICT_PREFIXES
        .iter()
        .any(|prefix| message.starts_with(prefix))
    {
        HotkeyRegistrationStatus::Conflict {
            accelerator: accelerator.to_string(),
        }
    } else {
        HotkeyRegistrationStatus::unavailable(CODE_REGISTER_FAILED, message)
    }
}

/// Strips control and bidi characters and bounds the length before a message reaches the UI.
fn sanitize_message(message: &str) -> String {
    message
        .chars()
        .filter(|ch| {
            let code = *ch as u32;
            !(code <= 0x1f
                || (0x7f..=0x9f).contains(&code)
                || matches!(ch, '\u{2028}' | '\u{2029}')
                || ('\u{202a}'..='\u{202e}').contains(ch)
                || ('\u{2066}'..='\u{2069}').contains(ch))
        })
        .take(MAX_MESSAGE_CHARS)
        .collect()
}

fn summon_state<R: Runtime>(app: &AppHandle<R>) -> tauri::State<'_, SummonHotkeyState> {
    if app.try_state::<SummonHotkeyState>().is_none() {
        app.manage(SummonHotkeyState::default());
    }
    app.state::<SummonHotkeyState>()
}

fn release_current<R: Runtime>(plugin: &GlobalShortcut<R>, current: &mut Option<Shortcut>) {
    if let Some(previous) = current.take() {
        if let Err(error) = plugin.unregister(previous) {
            tracing::warn!("failed to unregister previous summon hotkey: {error}");
        }
    }
}

/// Registers `shortcut` as the summon hotkey, replacing the previous one; `None` or blank
/// clears it. Idempotent for an accelerator that is already held.
///
/// Blocking: the plugin registers on the main thread and waits for it, so async callers go
/// through `ferryx_foundation::blocking::run_blocking` (see `cmd_global_hotkey_set`).
pub fn apply_summon_hotkey<R: Runtime>(
    app: &AppHandle<R>,
    shortcut: Option<&str>,
) -> HotkeyRegistrationStatus {
    let requested = shortcut.map(str::trim).filter(|value| !value.is_empty());
    let parsed = match requested.map(str::parse::<Shortcut>) {
        None => None,
        Some(Ok(parsed)) => Some(parsed),
        Some(Err(error)) => {
            return HotkeyRegistrationStatus::unavailable(
                CODE_INVALID_ACCELERATOR,
                error.to_string(),
            )
        }
    };
    let Some(plugin) = app.try_state::<GlobalShortcut<R>>() else {
        return match parsed {
            None => HotkeyRegistrationStatus::Unbound,
            Some(_) => HotkeyRegistrationStatus::unavailable(
                CODE_PLUGIN_UNAVAILABLE,
                "the global shortcut plugin is not initialized",
            ),
        };
    };
    let state = summon_state(app);
    let mut current = state.0.lock();

    let (Some(accelerator), Some(parsed)) = (requested, parsed) else {
        release_current(&plugin, &mut current);
        return HotkeyRegistrationStatus::Unbound;
    };
    if current.as_ref() == Some(&parsed) && plugin.is_registered(parsed) {
        return HotkeyRegistrationStatus::Registered {
            accelerator: accelerator.to_string(),
        };
    }
    release_current(&plugin, &mut current);

    if cfg!(target_os = "linux") && is_wayland_session(|key| std::env::var(key).ok()) {
        return HotkeyRegistrationStatus::unavailable(
            CODE_WAYLAND_UNSUPPORTED,
            "the Wayland compositor does not allow applications to grab global shortcuts",
        );
    }

    let registration = plugin.on_shortcut(parsed, |app, _shortcut, event| {
        if event.state == ShortcutState::Pressed {
            super::reveal_main_window(app);
        }
    });
    match registration {
        Ok(()) => {
            *current = Some(parsed);
            HotkeyRegistrationStatus::Registered {
                accelerator: accelerator.to_string(),
            }
        }
        Err(error) => classify_register_error(accelerator, &error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app")
    }

    #[test]
    fn wayland_is_detected_from_display_or_session_type() {
        assert!(is_wayland_session(env_of(&[(
            "WAYLAND_DISPLAY",
            "wayland-0"
        )])));
        assert!(is_wayland_session(env_of(&[(
            "XDG_SESSION_TYPE",
            "Wayland"
        )])));
        assert!(!is_wayland_session(env_of(&[("XDG_SESSION_TYPE", "x11")])));
        assert!(!is_wayland_session(env_of(&[("WAYLAND_DISPLAY", "  ")])));
        assert!(!is_wayland_session(env_of(&[])));
    }

    #[test]
    fn already_registered_and_macos_register_failure_map_to_conflict() {
        use tauri_plugin_global_shortcut::Error;
        for message in [
            "HotKey already registered: HotKey { mods: SUPER, key: Space, id: 1 }",
            "Unable to register hotkey: RegisterEventHotKey failed for Space",
        ] {
            assert_eq!(
                classify_register_error(
                    "CmdOrCtrl+Shift+Space",
                    &Error::GlobalHotkey(message.into())
                ),
                HotkeyRegistrationStatus::Conflict {
                    accelerator: "CmdOrCtrl+Shift+Space".into()
                }
            );
        }
    }

    #[test]
    fn other_register_failures_map_to_unavailable_with_sanitized_message() {
        use tauri_plugin_global_shortcut::Error;
        let status = classify_register_error(
            "Alt+K",
            &Error::GlobalHotkey("Unable to register hotkey: no keycode\u{1b}[31m\u{202e}x".into()),
        );
        assert_eq!(
            status,
            HotkeyRegistrationStatus::Unavailable {
                code: CODE_REGISTER_FAILED.into(),
                message: "Unable to register hotkey: no keycode[31mx".into(),
            }
        );

        let main_thread =
            classify_register_error("Alt+K", &Error::RecvError(std::sync::mpsc::RecvError));
        assert!(matches!(
            main_thread,
            HotkeyRegistrationStatus::Unavailable { ref code, .. } if code == CODE_MAIN_THREAD_UNAVAILABLE
        ));
    }

    #[test]
    fn sanitized_message_is_bounded() {
        let long = "x".repeat(MAX_MESSAGE_CHARS * 2);
        assert_eq!(sanitize_message(&long).chars().count(), MAX_MESSAGE_CHARS);
    }

    #[test]
    fn clearing_without_plugin_is_unbound() {
        let app = mock_app();
        assert_eq!(
            apply_summon_hotkey(app.handle(), None),
            HotkeyRegistrationStatus::Unbound
        );
        assert_eq!(
            apply_summon_hotkey(app.handle(), Some("   ")),
            HotkeyRegistrationStatus::Unbound
        );
    }

    #[test]
    fn invalid_accelerator_is_unavailable_before_touching_the_plugin() {
        let app = mock_app();
        let status = apply_summon_hotkey(app.handle(), Some("Ctrl+NotAKey"));
        assert!(matches!(
            status,
            HotkeyRegistrationStatus::Unavailable { ref code, .. } if code == CODE_INVALID_ACCELERATOR
        ));
    }

    #[test]
    fn missing_plugin_is_unavailable_not_a_panic() {
        let app = mock_app();
        let status = apply_summon_hotkey(app.handle(), Some("CmdOrCtrl+Shift+Space"));
        assert!(matches!(
            status,
            HotkeyRegistrationStatus::Unavailable { ref code, .. } if code == CODE_PLUGIN_UNAVAILABLE
        ));
    }

    #[test]
    fn status_serializes_with_a_status_tag() {
        assert_eq!(
            serde_json::to_value(HotkeyRegistrationStatus::Unbound).unwrap(),
            serde_json::json!({ "status": "unbound" })
        );
        assert_eq!(
            serde_json::to_value(HotkeyRegistrationStatus::Conflict {
                accelerator: "Alt+Space".into()
            })
            .unwrap(),
            serde_json::json!({ "status": "conflict", "accelerator": "Alt+Space" })
        );
        assert_eq!(
            serde_json::to_value(HotkeyRegistrationStatus::unavailable(
                CODE_WAYLAND_UNSUPPORTED,
                "blocked"
            ))
            .unwrap(),
            serde_json::json!({
                "status": "unavailable",
                "code": "WAYLAND_GLOBAL_SHORTCUT_UNSUPPORTED",
                "message": "blocked"
            })
        );
    }
}
