pub use ferryx_browser::browser::security::*;

/// User agent for the system engine of this build, computed once.
///
/// WebView2 reports its real Chromium major (`tauri::webview_version()`); the
/// WebKit engines send a Safari UA with no Chrome token.
pub fn default_desktop_user_agent() -> &'static str {
    static USER_AGENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    USER_AGENT
        .get_or_init(|| {
            // Headless builds (`--no-default-features`) link no tauri: they use the fallback major.
            #[cfg(all(target_os = "windows", feature = "desktop"))]
            let webview_version = tauri::webview_version()
                .map_err(|error| {
                    tracing::warn!(%error, "could not read the WebView2 runtime version for the user agent")
                })
                .ok();
            #[cfg(not(all(target_os = "windows", feature = "desktop")))]
            let webview_version: Option<String> = None;
            system_user_agent(webview_version.as_deref())
        })
        .as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_user_agent_per_engine() {
        #[cfg(not(target_os = "windows"))]
        assert_eq!(default_desktop_user_agent(), system_user_agent(None));
        #[cfg(all(target_os = "windows", not(feature = "desktop")))]
        assert_eq!(default_desktop_user_agent(), windows_user_agent(None));
        #[cfg(target_os = "windows")]
        assert!(default_desktop_user_agent().starts_with(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/"
        ));
        let system = system_user_agent(None);

        let mac = macos_user_agent();
        assert!(!mac.contains("Chrome/"), "{mac}");
        assert!(mac.contains("Macintosh; Intel Mac OS X 10_15_7"));
        assert!(mac.ends_with("Version/18.0 Safari/605.1.15"));
        #[cfg(target_os = "macos")]
        assert_eq!(system, mac);

        assert!(
            windows_user_agent(Some("131.0.2903.112")).contains("Chrome/131.0.0.0 Safari/537.36")
        );
        assert!(windows_user_agent(None).contains("Chrome/133.0.0.0"));
        assert!(windows_user_agent(Some("garbage")).contains("Chrome/133.0.0.0"));
        #[cfg(target_os = "windows")]
        assert!(system.contains("Windows NT 10.0; Win64; x64"));

        #[cfg(target_os = "linux")]
        assert!(!system.contains("Chrome/"), "{system}");
    }
}
