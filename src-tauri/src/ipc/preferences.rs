use std::collections::BTreeMap;
#[cfg(feature = "native-terminal")]
use std::sync::Arc;

use serde::Deserialize;
#[cfg(feature = "native-terminal")]
use tauri::{AppHandle, Runtime, State};
#[cfg(feature = "native-terminal")]
use tokio::sync::oneshot;

#[cfg(feature = "native-terminal")]
use crate::daemon::DaemonClient;
use crate::ipc::{run_blocking, IpcError};
#[cfg(feature = "native-terminal")]
use crate::native_terminal::composition::LogicalBounds;
#[cfg(feature = "native-terminal")]
use crate::native_terminal::surface_host::{
    NativeTerminalBoundsRequest, NativeTerminalSurfaceHostState,
};
use crate::terminal::{
    cached_terminal_preferences, reload_terminal_preferences, set_terminal_appearance,
    set_terminal_preference_overrides, set_terminal_theme_palette_override, TerminalAppearance,
    TerminalPreferenceOverrides, TerminalPreferences, TerminalThemePaletteOverride,
};

// FIFO across the entire cache -> native sessions -> window-background transaction.
// Hold through main-thread acknowledgement, not merely until the dispatch is queued.
pub(crate) static THEME_SYNC: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Local terminal overrides from the settings UI, where `null` means "follow Ghostty".
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOverridesRequest {
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default)]
    pub font_size: Option<f32>,
    #[serde(default)]
    pub macos_option_as_alt: Option<bool>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub scrollback: Option<usize>,
    #[serde(default)]
    pub scrollback_compression: Option<bool>,
    #[serde(default)]
    pub persist_scrollback_across_reboots: Option<bool>,
    pub scroll_on_output: Option<bool>,
    #[serde(default)]
    pub cursor_style: Option<String>,
    #[serde(default)]
    pub cursor_blink: Option<bool>,
    #[serde(default)]
    pub ligatures: Option<bool>,
    #[serde(default)]
    pub background_opacity: Option<f32>,
    #[serde(default)]
    pub padding: Option<u32>,
    /// Environment variables of the terminal profile in use, for new local shells.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl From<TerminalOverridesRequest> for TerminalPreferenceOverrides {
    fn from(request: TerminalOverridesRequest) -> Self {
        Self {
            font_family: request.font_family,
            font_size: request.font_size,
            macos_option_as_alt: request.macos_option_as_alt,
            shell: request.shell,
            scrollback: request.scrollback,
            scrollback_compression: request.scrollback_compression,
            persist_scrollback_across_reboots: request.persist_scrollback_across_reboots,
            scroll_on_output: request.scroll_on_output,
            cursor_style: request.cursor_style,
            cursor_blink: request.cursor_blink,
            ligatures: request.ligatures,
            background_opacity: request.background_opacity,
            padding: request.padding,
            env: request.env,
        }
    }
}

/// Re-renders every attached native terminal with the current font metrics and pushes the new
/// grid size to the daemon, so a font change is visible without waiting for a resize event.
#[cfg(feature = "native-terminal")]
async fn rerender_native_sessions<R: Runtime>(
    app: &AppHandle<R>,
    daemon_client: &DaemonClient,
    state: &NativeTerminalSurfaceHostState,
) -> Result<(), IpcError> {
    state.reapply_theme_to_sessions();
    state.reapply_scrollback_to_sessions();

    // Each session renders against the window that owns its surface; every hop runs on the one
    // main thread, so a single dispatch through any app window covers all of them.
    let sessions: Vec<(String, LogicalBounds, tauri::Window<R>)> = state
        .registered_session_ids()
        .into_iter()
        .filter_map(|session_id| {
            let bounds = state.session_logical_bounds(&session_id)?;
            let window = crate::window_registry::window_for_session(app, &session_id)?;
            Some((session_id, bounds, window))
        })
        .collect();
    if sessions.is_empty() {
        return Ok(());
    }

    let window = sessions[0].2.clone();
    let state_inner = state.clone();
    let (sender, receiver) = oneshot::channel();
    window
        .run_on_main_thread(move || {
            let resized = sessions
                .into_iter()
                .filter_map(|(session_id, bounds, surface_window)| {
                    let request = NativeTerminalBoundsRequest {
                        session_id: session_id.clone(),
                        bounds,
                    };
                    state_inner
                        .render(&surface_window, request)
                        .ok()
                        .map(|receipt| (session_id, receipt.cols, receipt.rows))
                })
                .collect::<Vec<_>>();
            let _ = sender.send(resized);
        })
        .map_err(|error| {
            IpcError::internal(format!(
                "Could not dispatch native terminal font re-render: {error}"
            ))
        })?;

    let resized = receiver.await.map_err(|_| {
        IpcError::internal("Main thread stopped before native terminal font re-render completed")
    })?;

    for (session_id, cols, rows) in resized {
        let _ = daemon_client.resize_terminal(&session_id, cols, rows).await;
    }
    Ok(())
}

/// Re-imports the Ghostty configuration and returns it without local overrides applied.
#[cfg(feature = "native-terminal")]
#[tauri::command]
pub async fn cmd_terminal_preferences<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    state: State<'_, NativeTerminalSurfaceHostState>,
) -> Result<TerminalPreferences, IpcError> {
    let _theme_sync = THEME_SYNC.lock().await;
    let mut imported = run_blocking(|| Ok(reload_terminal_preferences().as_ref().clone())).await?;
    if let Ok(crate::daemon::protocol::DaemonResponse::ScrollbackPersistenceOk { enabled }) =
        daemon_client
            .send_request(crate::daemon::protocol::DaemonRequest::GetScrollbackPersistence)
            .await
    {
        imported.persist_scrollback_across_reboots = enabled;
    }
    rerender_native_sessions(&app, daemon_client.inner(), state.inner()).await?;
    Ok(imported)
}

#[cfg(not(feature = "native-terminal"))]
#[tauri::command]
pub async fn cmd_terminal_preferences() -> Result<TerminalPreferences, IpcError> {
    let _theme_sync = THEME_SYNC.lock().await;
    run_blocking(|| Ok(reload_terminal_preferences().as_ref().clone())).await
}

#[cfg(feature = "native-terminal")]
#[tauri::command]
pub async fn cmd_terminal_apply_overrides<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    overrides: TerminalOverridesRequest,
) -> Result<TerminalPreferences, IpcError> {
    let _theme_sync = THEME_SYNC.lock().await;
    let persist_scrollback = overrides.persist_scrollback_across_reboots;
    let effective = run_blocking(move || {
        Ok(set_terminal_preference_overrides(overrides.into())
            .as_ref()
            .clone())
    })
    .await?;
    if let Some(enabled) = persist_scrollback {
        if let Err(error) = daemon_client
            .send_request(
                crate::daemon::protocol::DaemonRequest::SetScrollbackPersistence { enabled },
            )
            .await
        {
            tracing::warn!(
                %error,
                enabled,
                "Failed to sync persistScrollbackAcrossReboots preference to daemon"
            );
        }
    }
    rerender_native_sessions(&app, daemon_client.inner(), state.inner()).await?;
    // The window backdrop carries the background opacity.
    #[cfg(target_os = "macos")]
    refresh_window_background(&app).await?;
    Ok(effective)
}

#[cfg(not(feature = "native-terminal"))]
#[tauri::command]
pub async fn cmd_terminal_apply_overrides(
    overrides: TerminalOverridesRequest,
) -> Result<TerminalPreferences, IpcError> {
    let _theme_sync = THEME_SYNC.lock().await;
    run_blocking(move || {
        Ok(set_terminal_preference_overrides(overrides.into())
            .as_ref()
            .clone())
    })
    .await
}

/// Records the appearance and returns whether it changed plus the effective preferences.
///
/// Re-imports the Ghostty theme from disk on change, so it always runs on a blocking thread.
async fn push_terminal_appearance(
    appearance: TerminalAppearance,
) -> Result<(bool, TerminalPreferences), IpcError> {
    run_blocking(move || {
        let changed = set_terminal_appearance(appearance);
        Ok((changed, cached_terminal_preferences().as_ref().clone()))
    })
    .await
}

/// Repaints the macOS window backing with the current theme background.
///
/// `apply_viewport` already does this on every viewport update, but with no visible session no
/// update arrives, so the backing would keep the previous appearance's color.
#[cfg(all(feature = "native-terminal", target_os = "macos"))]
async fn refresh_window_background<R: Runtime>(app: &AppHandle<R>) -> Result<(), IpcError> {
    use tauri::Manager;

    let windows: Vec<tauri::Window<R>> = app
        .windows()
        .into_iter()
        .filter(|(label, _)| crate::window_registry::is_app_window_label(label))
        .map(|(_, window)| window)
        .collect();
    let Some(window) = windows.first().cloned() else {
        tracing::warn!("No Ferryx window is available; window background not refreshed");
        return Ok(());
    };
    let background = crate::native_terminal::renderer::RendererTheme::from(
        cached_terminal_preferences().as_ref(),
    )
    .window_background();
    let (sender, receiver) = oneshot::channel();
    window
        .run_on_main_thread(move || {
            for target in windows {
                let Ok(raw_window) = target.ns_window() else {
                    continue;
                };
                if raw_window.is_null() {
                    continue;
                }
                // SAFETY: the pointer comes from Tauri for a live window and is used on the main
                // thread, matching the setup path in lib.rs.
                let native_window = unsafe { &*(raw_window as *const objc2_app_kit::NSWindow) };
                crate::native_terminal::platform::macos::configure_window_background(
                    native_window,
                    background,
                );
            }
            let _ = sender.send(());
        })
        .map_err(|error| {
            IpcError::internal(format!(
                "Could not dispatch native terminal window background refresh: {error}"
            ))
        })?;
    receiver.await.map_err(|_| {
        IpcError::internal("Main thread stopped before window background refresh completed")
    })
}

/// Pushes the resolved app appearance and re-themes every live native session when it changed.
#[cfg(feature = "native-terminal")]
#[tauri::command]
pub async fn cmd_terminal_set_appearance<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    appearance: TerminalAppearance,
) -> Result<TerminalPreferences, IpcError> {
    let _theme_sync = THEME_SYNC.lock().await;
    let (changed, effective) = push_terminal_appearance(appearance).await?;
    if changed {
        let rerendered = rerender_native_sessions(&app, daemon_client.inner(), state.inner()).await;
        // After the theme is re-applied, so an OSC 11 query answering the report sees new colors.
        state.report_color_scheme_to_sessions(appearance);
        rerendered?;
        #[cfg(target_os = "macos")]
        refresh_window_background(&app).await?;
    }
    Ok(effective)
}

#[cfg(not(feature = "native-terminal"))]
#[tauri::command]
pub async fn cmd_terminal_set_appearance(
    appearance: TerminalAppearance,
) -> Result<TerminalPreferences, IpcError> {
    let _theme_sync = THEME_SYNC.lock().await;
    push_terminal_appearance(appearance)
        .await
        .map(|(_, effective)| effective)
}

async fn push_terminal_theme_palette(
    palette: Option<TerminalThemePaletteOverride>,
) -> Result<(bool, TerminalPreferences), IpcError> {
    run_blocking(move || {
        let changed = set_terminal_theme_palette_override(palette);
        Ok((changed, cached_terminal_preferences().as_ref().clone()))
    })
    .await
}

#[cfg(feature = "native-terminal")]
#[tauri::command]
pub async fn cmd_terminal_set_theme_palette<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    state: State<'_, NativeTerminalSurfaceHostState>,
    palette: Option<TerminalThemePaletteOverride>,
) -> Result<TerminalPreferences, IpcError> {
    let _theme_sync = THEME_SYNC.lock().await;
    let (changed, effective) = push_terminal_theme_palette(palette).await?;
    if changed {
        rerender_native_sessions(&app, daemon_client.inner(), state.inner()).await?;
        #[cfg(target_os = "macos")]
        refresh_window_background(&app).await?;
    }
    Ok(effective)
}

#[cfg(not(feature = "native-terminal"))]
#[tauri::command]
pub async fn cmd_terminal_set_theme_palette(
    palette: Option<TerminalThemePaletteOverride>,
) -> Result<TerminalPreferences, IpcError> {
    let _theme_sync = THEME_SYNC.lock().await;
    push_terminal_theme_palette(palette)
        .await
        .map(|(_, effective)| effective)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::terminal::{
        load_terminal_preferences_from_path_for, preference_cache_test_lock, terminal_appearance,
    };

    fn write_theme(dir: &Path, name: &str, background: &str) -> String {
        let path = dir.join(name);
        fs::write(&path, format!("background = {background}\n")).expect("write theme");
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn theme_transactions_are_fifo_through_effect_acknowledgement() {
        use std::future::Future;

        let _cache_lock = preference_cache_test_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let previous = terminal_appearance();
            let first = THEME_SYNC.lock().await;
            let palette = TerminalThemePaletteOverride {
                background: Some("#123456".to_string()),
                ..Default::default()
            };
            // Poll each lock future before releasing the first transaction: the queue order is
            // deterministic and no wall-clock scheduling or sleeps determine the assertion.
            let appearance_lock = THEME_SYNC.lock();
            let palette_lock = THEME_SYNC.lock();
            tokio::pin!(appearance_lock, palette_lock);
            std::future::poll_fn(|cx| {
                assert!(appearance_lock.as_mut().poll(cx).is_pending());
                assert!(palette_lock.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            drop(first);
            let appearance_guard =
                tokio::time::timeout(std::time::Duration::from_secs(5), appearance_lock)
                    .await
                    .unwrap();
            let (_, effective) = push_terminal_appearance(TerminalAppearance::Light)
                .await
                .unwrap();
            assert_eq!(terminal_appearance(), TerminalAppearance::Light);
            std::future::poll_fn(|cx| {
                assert!(palette_lock.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            // This stands for the completed native/main-thread effect acknowledgement.
            assert_eq!(
                effective.theme.background,
                cached_terminal_preferences().theme.background
            );
            drop(appearance_guard);
            let palette_guard =
                tokio::time::timeout(std::time::Duration::from_secs(5), palette_lock)
                    .await
                    .unwrap();
            let (_, effective) = push_terminal_theme_palette(Some(palette)).await.unwrap();
            assert_eq!(effective.theme.background, "#123456");
            assert_eq!(cached_terminal_preferences().theme.background, "#123456");
            let (_, reset) = push_terminal_theme_palette(None).await.unwrap();
            assert_eq!(
                reset.theme.background,
                crate::terminal::cached_imported_terminal_preferences()
                    .theme
                    .background
            );
            set_terminal_appearance(previous);
            drop(palette_guard);
        });
    }

    #[test]
    fn set_appearance_rethemes_only_on_change() {
        let _lock = preference_cache_test_lock();
        let previous = terminal_appearance();

        set_terminal_appearance(TerminalAppearance::Dark);
        assert!(set_terminal_appearance(TerminalAppearance::Light));
        assert!(!set_terminal_appearance(TerminalAppearance::Light));
        assert_eq!(terminal_appearance(), TerminalAppearance::Light);

        // Absolute theme paths keep the lookup inside the temp dir.
        let temp = tempfile::tempdir().expect("tempdir");
        let light = write_theme(temp.path(), "bright", "#fafafa");
        let dark = write_theme(temp.path(), "night", "#101010");
        let config = temp.path().join("config");
        fs::write(&config, format!("theme = light:{light},dark:{dark}\n")).expect("write config");

        let light_prefs =
            load_terminal_preferences_from_path_for(&config, TerminalAppearance::Light);
        let dark_prefs = load_terminal_preferences_from_path_for(&config, TerminalAppearance::Dark);
        assert_eq!(light_prefs.theme.background, "#fafafa");
        assert_eq!(dark_prefs.theme.background, "#101010");
        assert_ne!(light_prefs.theme.background, dark_prefs.theme.background);

        set_terminal_appearance(previous);
    }

    #[test]
    fn appearance_argument_rejects_unknown_values_with_a_typed_error() {
        assert_eq!(
            serde_json::from_value::<TerminalAppearance>(serde_json::json!("light"))
                .expect("light deserializes"),
            TerminalAppearance::Light
        );
        assert_eq!(
            serde_json::from_value::<TerminalAppearance>(serde_json::json!("dark"))
                .expect("dark deserializes"),
            TerminalAppearance::Dark
        );
        let error = serde_json::from_value::<TerminalAppearance>(serde_json::json!("blue"))
            .expect_err("unknown appearance must not deserialize");
        assert!(error.is_data(), "expected a data error, got {error:?}");
    }
}
