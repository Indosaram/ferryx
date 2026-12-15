//! Trackpad and touch gestures for a system-webview browser tab: two-finger swipe for back and
//! forward, and pinch to zoom. Installed once per tab on the main thread, next to the site
//! permission hooks.
//!
//! Autoplay: Chromium tabs wait for a user gesture before playing sound (engine switch). On the
//! system webview the policy is fixed when the webview is created: Windows named and private
//! profiles own a WebView2 environment (their own data folder) and get [`WEBVIEW2_AUTOPLAY_ARG`]
//! through `additional_browser_args`. The default profile cannot
//! ([`AutoplayLimit::SharedAppEnvironment`]): it shares the app webview's data folder so its
//! cookies and storage carry over, WebView2 refuses a second environment on one folder with
//! different arguments, and putting the policy on the app window would mute app sounds that play
//! before any click (the mail arrival chime). macOS and Linux cannot be gated
//! ([`AutoplayLimit::NoAutoplaySetter`]): wry 0.55.1 has `WebViewBuilder::with_autoplay`
//! (default `true`; `false` keeps WKWebView's `mediaTypesRequiringUserActionForPlayback` and
//! WebKitGTK's default policy), but tauri-runtime-wry 2.11.4's `create_webview` never calls it
//! and tauri 2.11.5's `WebviewBuilder` has no autoplay setter, so `attributes.autoplay` is
//! always `true`. `with_webview_configuration` (macOS) does not help: wry applies
//! `setMediaTypesRequiringUserActionForPlayback(None)` to a supplied configuration too, and
//! both properties are construct-only ([`system_autoplay_gated`] reports which tabs are gated).

/// WebView2 arguments for a named or private profile: wry's defaults plus gesture-gated autoplay.
#[cfg(any(target_os = "windows", test))]
pub const WEBVIEW2_AUTOPLAY_ARG: &str =
    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=user-gesture-required";

/// Why a system-webview tab autoplays without waiting for a user gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoplayLimit {
    /// Windows default profile: it lives in the app webview's WebView2 environment.
    SharedAppEnvironment,
    /// macOS and Linux: tauri exposes no autoplay setter for the system webview.
    NoAutoplaySetter,
}

/// Whether a system-webview tab of this profile waits for a user gesture before autoplaying,
/// or the limit that keeps it from doing so.
pub fn system_autoplay_gated(
    profile: &crate::browser::model::BrowserProfileId,
) -> Result<(), AutoplayLimit> {
    if !cfg!(target_os = "windows") {
        return Err(AutoplayLimit::NoAutoplaySetter);
    }
    match profile {
        crate::browser::model::BrowserProfileId::Default => {
            Err(AutoplayLimit::SharedAppEnvironment)
        }
        _ => Ok(()),
    }
}

/// Turns on swipe navigation and pinch zoom for the tab's webview. Failures are logged; the tab
/// keeps working without the gesture.
#[cfg(feature = "desktop")]
pub fn install<R: tauri::Runtime>(webview: &tauri::Webview<R>, browser_id: &str) {
    let browser_id = browser_id.to_string();
    let result = webview.with_webview(move |platform| platform::enable(platform, &browser_id));
    if let Err(error) = result {
        tracing::warn!(%error, "could not reach the browser webview to enable gestures");
    }
}

#[cfg(all(feature = "desktop", target_os = "macos"))]
mod platform {
    use objc2_web_kit::WKWebView;

    pub fn enable(platform: tauri::webview::PlatformWebview, browser_id: &str) {
        let view = platform.inner();
        if view.is_null() {
            tracing::warn!(%browser_id, "browser webview has no native handle; gestures stay off");
            return;
        }
        // SAFETY: tauri hands us the live WKWebView on the main thread.
        let native: &WKWebView = unsafe { &*view.cast() };
        unsafe {
            native.setAllowsBackForwardNavigationGestures(true);
            native.setAllowsMagnification(true);
        }
    }
}

#[cfg(all(feature = "desktop", target_os = "windows"))]
mod platform {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Settings5, ICoreWebView2Settings6,
    };
    use windows::core::Interface;

    pub fn enable(platform: tauri::webview::PlatformWebview, browser_id: &str) {
        let result = (|| -> windows::core::Result<()> {
            let settings = unsafe { platform.controller().CoreWebView2()?.Settings()? };
            unsafe {
                settings
                    .cast::<ICoreWebView2Settings5>()?
                    .SetIsPinchZoomEnabled(true)?
            };
            unsafe {
                settings
                    .cast::<ICoreWebView2Settings6>()?
                    .SetIsSwipeNavigationEnabled(true)?
            };
            Ok(())
        })();
        if let Err(error) = result {
            tracing::warn!(%browser_id, %error, "this WebView2 runtime has no pinch or swipe settings");
        }
    }
}

#[cfg(all(feature = "desktop", target_os = "linux"))]
mod platform {
    use webkit2gtk::{SettingsExt, WebViewExt};

    pub fn enable(platform: tauri::webview::PlatformWebview, browser_id: &str) {
        // Pinch zoom is on by default in WebKitGTK; swipe navigation is opt-in.
        match platform.inner().settings() {
            Some(settings) => settings.set_enable_back_forward_navigation_gestures(true),
            None => {
                tracing::warn!(%browser_id, "browser webview has no settings; swipe navigation stays off")
            }
        }
    }
}

#[cfg(all(
    feature = "desktop",
    not(any(target_os = "macos", target_os = "windows", target_os = "linux"))
))]
mod platform {
    pub fn enable(_platform: tauri::webview::PlatformWebview, browser_id: &str) {
        tracing::debug!(%browser_id, "browser gestures are not supported on this platform");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webview2_autoplay_args_keep_wry_defaults() {
        assert!(WEBVIEW2_AUTOPLAY_ARG
            .starts_with("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection"));
        assert!(WEBVIEW2_AUTOPLAY_ARG.ends_with("--autoplay-policy=user-gesture-required"));
        assert!(!WEBVIEW2_AUTOPLAY_ARG.contains("no-user-gesture-required"));
    }

    #[test]
    fn windows_gates_every_profile_but_the_default() {
        use crate::browser::model::BrowserProfileId;
        let gated = |profile| system_autoplay_gated(&profile);
        if cfg!(target_os = "windows") {
            assert_eq!(
                gated(BrowserProfileId::Default),
                Err(AutoplayLimit::SharedAppEnvironment)
            );
            assert_eq!(gated(BrowserProfileId::Private), Ok(()));
            assert_eq!(gated(BrowserProfileId::Named("work".into())), Ok(()));
        } else {
            for profile in [
                BrowserProfileId::Default,
                BrowserProfileId::Private,
                BrowserProfileId::Named("work".into()),
            ] {
                assert_eq!(gated(profile), Err(AutoplayLimit::NoAutoplaySetter));
            }
        }
    }
}
