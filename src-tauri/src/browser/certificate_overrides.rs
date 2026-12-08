//! Hosts the user chose to load past an untrusted certificate. Every engine keeps that exception
//! for the life of the process and skips the prompt on later loads of the host: WKWebView through
//! the bridge's `ACCEPTED_HOSTS` (every system tab of the process), WebView2 through
//! `ALWAYS_ALLOW`, WebKitGTK through `allow_tls_certificate_for_host`, and the Chromium engine
//! after `cont()`, each for its profile's data store. An https page on such a host is therefore
//! not a secure connection, in every window, and `BrowserState::certificate_overridden` says so.
//!
//! The set only grows. Keyed by host rather than by certificate, it can name a host the engine
//! would still prompt for (another certificate, a restarted Chromium engine); the address bar then
//! warns where it might have shown the lock, never the other way round.

use crate::browser::model::{BrowserEngine, BrowserProfileId};
use parking_lot::RwLock;
use std::collections::HashSet;
use std::sync::LazyLock;

/// The engine store an exception lives in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Scope {
    /// Every tab of the engine in this process.
    Process(BrowserEngine),
    /// One profile's data store of the engine.
    Profile(BrowserEngine, String),
}

fn scope(engine: BrowserEngine, profile: &BrowserProfileId) -> Scope {
    // The macOS bridge answers every WKWebView tab's challenge from one `ACCEPTED_HOSTS`.
    if cfg!(target_os = "macos") && engine == BrowserEngine::System {
        return Scope::Process(engine);
    }
    Scope::Profile(engine, profile.as_str().to_string())
}

static OVERRIDES: LazyLock<RwLock<HashSet<(Scope, String)>>> = LazyLock::new(Default::default);

/// The host of `url`, lowercased, as the exceptions are keyed.
pub fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url).ok()?.host_str().map(str::to_ascii_lowercase)
}

/// `host` as [`host_of`] reads it from a URL: engines name it with a port (Chromium) or an
/// unbracketed IPv6 address (WebKit).
fn normalize(host: &str) -> Option<String> {
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    host_of(&format!("https://{host}/")).or_else(|| host_of(&format!("https://[{host}]/")))
}

/// Records that a tab of `engine` and `profile` proceeded past `host`'s certificate. Returns
/// the host as URLs name it when the exception is new.
pub fn record(engine: BrowserEngine, profile: &BrowserProfileId, host: &str) -> Option<String> {
    let host = normalize(host)?;
    OVERRIDES.write().insert((scope(engine, profile), host.clone())).then_some(host)
}

/// Whether a tab of `engine` and `profile` showing `url` loads it past a certificate error.
pub fn covers(engine: BrowserEngine, profile: &BrowserProfileId, url: &str) -> bool {
    let Some(host) = host_of(url) else { return false };
    OVERRIDES.read().contains(&(scope(engine, profile), host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exception_covers_its_host_in_its_own_engine_store_only() {
        let named = BrowserProfileId::Named("work".into());
        assert_eq!(
            record(BrowserEngine::Chromium, &named, "Scope.Cert-Test.example:8443").as_deref(),
            Some("scope.cert-test.example"),
        );
        assert_eq!(record(BrowserEngine::Chromium, &named, "scope.cert-test.example"), None, "recorded once");

        assert!(covers(BrowserEngine::Chromium, &named, "https://scope.cert-test.example/a?b"));
        assert!(covers(BrowserEngine::Chromium, &named, "https://SCOPE.cert-test.example:8443/"));
        assert!(!covers(BrowserEngine::Chromium, &named, "https://other.cert-test.example/"));
        assert!(!covers(BrowserEngine::Chromium, &BrowserProfileId::Default, "https://scope.cert-test.example/"));
        assert!(!covers(BrowserEngine::System, &named, "https://scope.cert-test.example/"));
        assert!(!covers(BrowserEngine::Chromium, &named, "not a url"));
    }

    #[test]
    fn a_system_webview_exception_spans_profiles_exactly_where_the_engine_does() {
        assert!(record(BrowserEngine::System, &BrowserProfileId::Default, "system.cert-test.example").is_some());
        assert!(covers(BrowserEngine::System, &BrowserProfileId::Default, "https://system.cert-test.example/"));
        // WKWebView's `ACCEPTED_HOSTS` is process-wide; the other engines keep it per profile.
        assert_eq!(
            covers(BrowserEngine::System, &BrowserProfileId::Private, "https://system.cert-test.example/"),
            cfg!(target_os = "macos"),
        );
        assert!(!covers(BrowserEngine::Chromium, &BrowserProfileId::Default, "https://system.cert-test.example/"));
    }

    #[test]
    fn an_unbracketed_ipv6_host_matches_its_url() {
        assert_eq!(record(BrowserEngine::System, &BrowserProfileId::Default, "::1").as_deref(), Some("[::1]"));
        assert!(covers(BrowserEngine::System, &BrowserProfileId::Default, "https://[::1]:8443/"));
    }

    #[test]
    fn an_empty_host_is_not_recorded() {
        assert_eq!(record(BrowserEngine::System, &BrowserProfileId::Default, "  "), None);
    }
}
