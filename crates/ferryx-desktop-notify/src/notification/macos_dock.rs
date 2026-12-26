//! Minimal macOS Dock badge adapter (main-thread `NSDockTile.setBadgeLabel`).

use ferryx_notify::format_badge_label;
use tauri::{AppHandle, Runtime};

#[cfg(target_os = "macos")]
pub(super) fn apply_dock_badge_label(label: Option<&str>) -> Result<(), String> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::NSString;

    let label_ns = label.map(NSString::from_str);
    let res = objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
        let Some(mtm) = MainThreadMarker::new() else {
            return Err("must be called on the macOS main thread".to_string());
        };
        let app = NSApplication::sharedApplication(mtm);
        app.dockTile().setBadgeLabel(label_ns.as_deref());
        Ok(())
    }));
    match res {
        Ok(inner) => inner,
        Err(_) => Err("objc exception raised while setting Dock badge".to_string()),
    }
}

/// Apply the numeric Dock badge on macOS via the main thread; returns `Ok(false)` on other OSes.
pub(super) async fn set_dock_badge_count<R: Runtime>(
    app: &AppHandle<R>,
    count: u32,
) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        let label = format_badge_label(count);
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.run_on_main_thread(move || {
            let _ = tx.send(apply_dock_badge_label(label.as_deref()));
        })
        .map_err(|error| format!("failed to schedule Dock badge update: {error}"))?;
        rx.await
            .map_err(|_| "Dock badge main-thread task dropped".to_string())??;
        Ok(true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, format_badge_label(count));
        Ok(false)
    }
}
