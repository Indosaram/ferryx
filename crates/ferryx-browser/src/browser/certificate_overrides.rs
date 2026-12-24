//! Hosts the user chose to load past an untrusted certificate, per engine and profile. Every
//! engine skips the prompt on later loads of the host in that profile's data store: WKWebView
//! through the macOS bridge, which answers from this set (see [`accepts`]), WebView2 through
//! `ALWAYS_ALLOW`, WebKitGTK through `allow_tls_certificate_for_host`, and the Chromium engine
//! after `cont()`. An https page on such a host is therefore not a secure connection in any
//! window of that profile, and `BrowserState::certificate_overridden` says so. An exception made
//! in a private tab never reaches a normal profile, nor one made in a normal profile a private tab.
//!
//! Keyed by host rather than by certificate, the set can name a host the engine would still
//! prompt for (another certificate, a restarted Chromium engine); the address bar then warns where
//! it might have shown the lock, never the other way round. So it only grows, except where this
//! set is the engine's only record of the exception: the macOS bridge's private exceptions end
//! with the last private tab (see [`end_session`]).

use crate::browser::model::{BrowserEngine, BrowserProfileId};
use parking_lot::RwLock;
use std::collections::HashSet;
use std::sync::LazyLock;

/// The engine store an exception lives in: one profile's data store of the engine.
type Scope = (BrowserEngine, String);

fn scope(engine: BrowserEngine, profile: &BrowserProfileId) -> Scope {
    (engine, profile.as_str().to_string())
}

static OVERRIDES: LazyLock<RwLock<HashSet<(Scope, String)>>> = LazyLock::new(Default::default);

/// Serializes the tests that rely on the system webview's private exceptions: on macOS, closing
/// any manager's last private tab drops them for the whole process.
#[cfg(test)]
pub(crate) static PRIVATE_SCOPE_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The host of `url`, lowercased, as the exceptions are keyed.
pub fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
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
    OVERRIDES
        .write()
        .insert((scope(engine, profile), host.clone()))
        .then_some(host)
}

/// Whether a tab of `engine` and `profile` showing `url` loads it past a certificate error.
pub fn covers(engine: BrowserEngine, profile: &BrowserProfileId, url: &str) -> bool {
    let Some(host) = host_of(url) else {
        return false;
    };
    OVERRIDES.read().contains(&(scope(engine, profile), host))
}

/// Whether a tab of `engine` and `profile` already proceeded past `host`'s certificate, with
/// `host` as the engine names it in a challenge.
pub fn accepts(engine: BrowserEngine, profile: &BrowserProfileId, host: &str) -> bool {
    normalize(host).is_some_and(|host| OVERRIDES.read().contains(&(scope(engine, profile), host)))
}

/// The last tab of `engine` and `profile` closed. A private session's exceptions end with it
/// where this set is the engine's only record of them; elsewhere the engine may still hold them,
/// so they stay and the address bar keeps warning.
pub fn end_session(engine: BrowserEngine, profile: &BrowserProfileId) {
    if ends_with_session(engine, profile) {
        forget(engine, profile);
    }
}

/// Whether `profile`'s exceptions of `engine` end with its last tab: a private profile's, where
/// this set is the engine's only record of them (the macOS bridge answers every WKWebView
/// certificate challenge from it).
fn ends_with_session(engine: BrowserEngine, profile: &BrowserProfileId) -> bool {
    profile.is_private() && cfg!(target_os = "macos") && engine == BrowserEngine::System
}

fn forget(engine: BrowserEngine, profile: &BrowserProfileId) {
    let gone = scope(engine, profile);
    OVERRIDES.write().retain(|(scope, _)| *scope != gone);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exception_covers_its_host_in_its_own_engine_store_only() {
        let named = BrowserProfileId::Named("work".into());
        assert_eq!(
            record(
                BrowserEngine::Chromium,
                &named,
                "Scope.Cert-Test.example:8443"
            )
            .as_deref(),
            Some("scope.cert-test.example"),
        );
        assert_eq!(
            record(BrowserEngine::Chromium, &named, "scope.cert-test.example"),
            None,
            "recorded once"
        );

        assert!(covers(
            BrowserEngine::Chromium,
            &named,
            "https://scope.cert-test.example/a?b"
        ));
        assert!(covers(
            BrowserEngine::Chromium,
            &named,
            "https://SCOPE.cert-test.example:8443/"
        ));
        assert!(!covers(
            BrowserEngine::Chromium,
            &named,
            "https://other.cert-test.example/"
        ));
        assert!(!covers(
            BrowserEngine::Chromium,
            &BrowserProfileId::Default,
            "https://scope.cert-test.example/"
        ));
        assert!(!covers(
            BrowserEngine::System,
            &named,
            "https://scope.cert-test.example/"
        ));
        assert!(!covers(BrowserEngine::Chromium, &named, "not a url"));
    }

    #[test]
    fn a_private_exception_and_a_normal_one_never_cover_each_other() {
        let _private = PRIVATE_SCOPE_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let work = BrowserProfileId::Named("work".into());
        assert!(record(
            BrowserEngine::System,
            &BrowserProfileId::Private,
            "private.cert-test.example"
        )
        .is_some());
        assert!(covers(
            BrowserEngine::System,
            &BrowserProfileId::Private,
            "https://private.cert-test.example/"
        ));
        assert!(accepts(
            BrowserEngine::System,
            &BrowserProfileId::Private,
            "PRIVATE.cert-test.example"
        ));
        for normal in [&BrowserProfileId::Default, &work] {
            assert!(!covers(
                BrowserEngine::System,
                normal,
                "https://private.cert-test.example/"
            ));
            assert!(!accepts(
                BrowserEngine::System,
                normal,
                "private.cert-test.example"
            ));
        }

        assert!(record(
            BrowserEngine::System,
            &BrowserProfileId::Default,
            "normal.cert-test.example"
        )
        .is_some());
        assert!(accepts(
            BrowserEngine::System,
            &BrowserProfileId::Default,
            "normal.cert-test.example"
        ));
        assert!(!accepts(
            BrowserEngine::System,
            &work,
            "normal.cert-test.example"
        ));
        assert!(!accepts(
            BrowserEngine::System,
            &BrowserProfileId::Private,
            "normal.cert-test.example"
        ));
        assert!(!accepts(
            BrowserEngine::Chromium,
            &BrowserProfileId::Default,
            "normal.cert-test.example"
        ));
    }

    #[test]
    fn forgetting_a_profile_drops_only_its_own_exceptions() {
        let profile = BrowserProfileId::Named("forget-me".into());
        let kept = BrowserProfileId::Named("keep-me".into());
        record(BrowserEngine::System, &profile, "forget.cert-test.example");
        record(
            BrowserEngine::Chromium,
            &profile,
            "forget.cert-test.example",
        );
        record(BrowserEngine::System, &kept, "forget.cert-test.example");

        forget(BrowserEngine::System, &profile);

        assert!(!accepts(
            BrowserEngine::System,
            &profile,
            "forget.cert-test.example"
        ));
        assert!(accepts(
            BrowserEngine::Chromium,
            &profile,
            "forget.cert-test.example"
        ));
        assert!(accepts(
            BrowserEngine::System,
            &kept,
            "forget.cert-test.example"
        ));
        // Proceeding again records it anew.
        assert!(record(BrowserEngine::System, &profile, "forget.cert-test.example").is_some());
    }

    #[test]
    fn only_the_macos_bridge_private_exceptions_end_with_the_session() {
        let work = BrowserProfileId::Named("work".into());
        assert_eq!(
            ends_with_session(BrowserEngine::System, &BrowserProfileId::Private),
            cfg!(target_os = "macos")
        );
        // The Chromium engine keeps its own record, so the exception stays and the bar warns.
        assert!(!ends_with_session(
            BrowserEngine::Chromium,
            &BrowserProfileId::Private
        ));
        assert!(!ends_with_session(
            BrowserEngine::System,
            &BrowserProfileId::Default
        ));
        assert!(!ends_with_session(BrowserEngine::System, &work));
    }

    #[test]
    fn an_unbracketed_ipv6_host_matches_its_url() {
        assert_eq!(
            record(BrowserEngine::System, &BrowserProfileId::Default, "::1").as_deref(),
            Some("[::1]")
        );
        assert!(covers(
            BrowserEngine::System,
            &BrowserProfileId::Default,
            "https://[::1]:8443/"
        ));
    }

    #[test]
    fn an_empty_host_is_not_recorded() {
        assert_eq!(
            record(BrowserEngine::System, &BrowserProfileId::Default, "  "),
            None
        );
    }
}
