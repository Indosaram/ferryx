//! Which native cache-bypassing reload each build target can reach.

/// Which native cache-bypassing reload this build can reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardReloadSupport {
    /// macOS WKWebView `reloadFromOrigin`.
    ReloadFromOrigin,
    /// Linux WebKitGTK `WebViewExt::reload_bypass_cache`.
    BypassCache,
    /// Windows WebView2 DevTools protocol `Page.reload` with `ignoreCache`.
    CdpIgnoreCache,
    /// No cache-bypassing reload binding on this target.
    Unsupported,
}

#[cfg(target_os = "macos")]
pub const fn hard_reload_support() -> HardReloadSupport {
    HardReloadSupport::ReloadFromOrigin
}

#[cfg(target_os = "linux")]
pub const fn hard_reload_support() -> HardReloadSupport {
    HardReloadSupport::BypassCache
}

#[cfg(target_os = "windows")]
pub const fn hard_reload_support() -> HardReloadSupport {
    HardReloadSupport::CdpIgnoreCache
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub const fn hard_reload_support() -> HardReloadSupport {
    HardReloadSupport::Unsupported
}

/// Whether this build can perform a cache-bypassing reload at all.
pub const fn hard_reload_supported() -> bool {
    !matches!(hard_reload_support(), HardReloadSupport::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected_support() -> HardReloadSupport {
        if cfg!(target_os = "macos") {
            HardReloadSupport::ReloadFromOrigin
        } else if cfg!(target_os = "linux") {
            HardReloadSupport::BypassCache
        } else if cfg!(target_os = "windows") {
            HardReloadSupport::CdpIgnoreCache
        } else {
            HardReloadSupport::Unsupported
        }
    }

    #[test]
    fn hard_reload_support_matches_the_compiled_target() {
        assert_eq!(hard_reload_support(), expected_support());
    }

    #[test]
    fn hard_reload_supported_is_false_only_without_a_native_path() {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        assert!(hard_reload_supported());
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        assert!(!hard_reload_supported());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn hard_reload_support_is_reload_from_origin_on_macos() {
        assert_eq!(hard_reload_support(), HardReloadSupport::ReloadFromOrigin);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hard_reload_support_is_bypass_cache_on_linux() {
        assert_eq!(hard_reload_support(), HardReloadSupport::BypassCache);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn hard_reload_support_is_cdp_ignore_cache_on_windows() {
        assert_eq!(hard_reload_support(), HardReloadSupport::CdpIgnoreCache);
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    #[test]
    fn hard_reload_support_is_unsupported_elsewhere() {
        assert_eq!(hard_reload_support(), HardReloadSupport::Unsupported);
    }
}
