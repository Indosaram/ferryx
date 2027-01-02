//! Native CEF network-level ad & tracker blocker running inside the engine process.
//!
//! Configuration arrives on the UI thread via [`Command::AdblockConfig`] and is read lock-free /
//! read-locked on CEF's IO thread inside [`ResourceRequestHandler::on_before_resource_load`].
//! Blocked sub-resources return [`ReturnValue::CANCEL`] and emit [`Event::AdblockBlocked`].
//! Top-level main-frame navigations (`ResourceType::MAIN_FRAME`) are never blocked, and per-site
//! exceptions (`allowed_hosts`) pause blocking for tabs whose top-level host matches.

use cef::*;
use ferryx_browser_engine_protocol::Event;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, RwLock};

#[derive(Default)]
struct AdblockConfigState {
    blocked_domains: HashSet<String>,
    allowed_hosts: HashSet<String>,
    exception_domains: HashSet<String>,
}

#[derive(Default)]
struct TabAdblockInfo {
    tab: String,
    page_host: String,
    blocked_count: u64,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static CONFIG: LazyLock<RwLock<AdblockConfigState>> = LazyLock::new(Default::default);
static TAB_STATE: LazyLock<Mutex<HashMap<i32, TabAdblockInfo>>> = LazyLock::new(Default::default);

fn normalize_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Pure-std host extraction for `http(s)` / `ws(s)` URLs.
pub(super) fn extract_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("ws")
        || scheme.eq_ignore_ascii_case("wss"))
    {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host_port.is_empty() {
        return None;
    }
    let host = if host_port.starts_with('[') {
        let end = host_port.find(']')?;
        &host_port[..=end]
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    normalize_domain(host)
}

/// O(labels) domain-suffix membership lookup (e.g., `ads.doubleclick.net` -> `doubleclick.net`).
fn match_domain_in_set<'a>(host: &str, set: &'a HashSet<String>) -> Option<&'a str> {
    if set.is_empty() || host.is_empty() {
        return None;
    }
    let mut candidate = host;
    loop {
        if let Some(matched) = set.get(candidate) {
            return Some(matched.as_str());
        }
        match candidate.split_once('.') {
            Some((_, rest)) if !rest.is_empty() => candidate = rest,
            _ => return None,
        }
    }
}

/// Returns whether native adblocking is currently active in this engine process.
pub(super) fn is_enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Replaces the engine's active adblock configuration (UI thread).
pub(super) fn configure(
    enabled: bool,
    blocked_domains: Vec<String>,
    allowed_hosts: Vec<String>,
    exception_domains: Vec<String>,
) {
    let blocked: HashSet<String> = blocked_domains
        .iter()
        .filter_map(|d| normalize_domain(d))
        .collect();
    let allowed: HashSet<String> = allowed_hosts
        .iter()
        .filter_map(|h| normalize_domain(h))
        .collect();
    let exceptions: HashSet<String> = exception_domains
        .iter()
        .filter_map(|d| normalize_domain(d))
        .collect();
    let active = enabled && !blocked.is_empty();
    let mut config = CONFIG
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    config.blocked_domains = blocked;
    config.allowed_hosts = allowed;
    config.exception_domains = exceptions;
    drop(config);
    ENABLED.store(active, Ordering::Release);
}

/// Associates a CEF browser identifier with its Ferryx tab id (UI thread).
pub(super) fn register_tab(browser_id: i32, tab: &str) {
    if browser_id <= 0 || tab.is_empty() {
        return;
    }
    let mut tabs = TAB_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = tabs.entry(browser_id).or_default();
    if entry.tab != tab {
        entry.tab = tab.to_string();
        entry.blocked_count = 0;
    }
}

/// Updates the top-level document host for `browser_id`, optionally resetting its per-page
/// blocked counter on main-frame navigation (UI thread). Returns the tab ID when a non-zero
/// `blocked_count` was reset to `0` so the caller can emit a reset event to the host.
fn update_tab_url_inner(browser_id: i32, url: &str, reset_count: bool) -> Option<String> {
    if browser_id <= 0 {
        return None;
    }
    let host = extract_host(url).unwrap_or_default();
    let mut tabs = TAB_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = tabs.get_mut(&browser_id)?;
    if !host.is_empty() {
        entry.page_host = host;
    } else if reset_count {
        entry.page_host.clear();
    }
    if reset_count {
        let had_blocks = entry.blocked_count > 0;
        entry.blocked_count = 0;
        if had_blocks && !entry.tab.is_empty() {
            return Some(entry.tab.clone());
        }
    }
    None
}

/// Updates the top-level document host for `browser_id`, optionally resetting its per-page
/// blocked counter on main-frame navigation (UI thread). When a non-zero counter resets to `0`,
/// emits [`Event::AdblockBlocked`] with `count = 0` so the host clears stale counts on clean or
/// allowlisted navigations.
pub(super) fn update_tab_url(browser_id: i32, url: &str, reset_count: bool) {
    if let Some(tab) = update_tab_url_inner(browser_id, url, reset_count) {
        super::emit(Event::AdblockBlocked {
            tab,
            count: 0,
            domain: String::new(),
        });
    }
}

/// Drops per-browser tracking when a CEF browser closes.
pub(super) fn forget_browser(browser_id: i32) {
    if browser_id <= 0 {
        return;
    }
    TAB_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&browser_id);
}

/// Drops per-tab tracking when Ferryx closes a tab.
pub(super) fn forget_tab(tab: &str) {
    TAB_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|_, info| info.tab != tab);
}

/// Clears all tracked tabs (engine shutdown).
pub(super) fn clear_all() {
    TAB_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

/// Evaluates whether a resource request should be cancelled. Safe to call on CEF's IO thread.
/// Returns `Some((tab_id, new_blocked_count, matched_domain))` when blocked.
fn evaluate_request(
    browser_id: i32,
    request_url: &str,
    fallback_page_url: Option<&str>,
    is_main_frame: bool,
) -> Option<(Option<String>, u64, String)> {
    if is_main_frame || !is_enabled() {
        return None;
    }
    let req_host = extract_host(request_url)?;

    let (known_tab, known_page_host) = if browser_id > 0 {
        let tabs = TAB_STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match tabs.get(&browser_id) {
            Some(info) => (
                (!info.tab.is_empty()).then(|| info.tab.clone()),
                (!info.page_host.is_empty()).then(|| info.page_host.clone()),
            ),
            None => (None, None),
        }
    } else {
        (None, None)
    };

    let page_host = known_page_host.or_else(|| fallback_page_url.and_then(extract_host));

    let matched_domain = {
        let config = CONFIG
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(ref ph) = page_host {
            if match_domain_in_set(ph, &config.allowed_hosts).is_some() {
                return None;
            }
        }
        if match_domain_in_set(&req_host, &config.exception_domains).is_some() {
            return None;
        }
        match_domain_in_set(&req_host, &config.blocked_domains)?.to_string()
    };

    let new_count = if browser_id > 0 {
        let mut tabs = TAB_STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(info) = tabs.get_mut(&browser_id) {
            info.blocked_count = info.blocked_count.saturating_add(1);
            info.blocked_count
        } else {
            1
        }
    } else {
        1
    };

    Some((known_tab, new_count, matched_domain))
}

wrap_resource_request_handler! {
    struct AdblockResourceRequestHandler;

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            if !is_enabled() {
                return ReturnValue::CONTINUE;
            }
            let Some(request) = request else {
                return ReturnValue::CONTINUE;
            };
            let resource_type = request.resource_type();
            if resource_type == ResourceType::MAIN_FRAME
                || resource_type == ResourceType::NAVIGATION_PRELOAD_MAIN_FRAME
            {
                return ReturnValue::CONTINUE;
            }
            let request_url = CefString::from(&request.url()).to_string();
            let first_party = CefString::from(&request.first_party_for_cookies()).to_string();
            let browser_id = browser.map(|b| b.identifier()).unwrap_or(0);
            if let Some((tab, count, domain)) = evaluate_request(
                browser_id,
                &request_url,
                (!first_party.is_empty()).then_some(first_party.as_str()),
                false,
            ) {
                if let Some(tab) = tab {
                    super::emit(Event::AdblockBlocked { tab, count, domain });
                }
                return ReturnValue::CANCEL;
            }
            ReturnValue::CONTINUE
        }
    }
}

// Delegates challenge & navigation checks to `challenges::EngineRequestHandler` while
// attaching `AdblockResourceRequestHandler` for sub-resource adblocking.
wrap_request_handler! {
    pub(super) struct AdblockRequestHandler {
        inner: RequestHandler,
    }

    impl RequestHandler {
        fn on_before_browse(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            user_gesture: ::std::os::raw::c_int,
            is_redirect: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            self.inner
                .on_before_browse(browser, frame, request, user_gesture, is_redirect)
        }

        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _is_navigation: ::std::os::raw::c_int,
            _is_download: ::std::os::raw::c_int,
            _request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut ::std::os::raw::c_int>,
        ) -> Option<ResourceRequestHandler> {
            if is_enabled() {
                Some(AdblockResourceRequestHandler::new())
            } else {
                None
            }
        }

        fn auth_credentials(
            &self,
            browser: Option<&mut Browser>,
            origin_url: Option<&CefString>,
            is_proxy: ::std::os::raw::c_int,
            host: Option<&CefString>,
            port: ::std::os::raw::c_int,
            realm: Option<&CefString>,
            scheme: Option<&CefString>,
            callback: Option<&mut AuthCallback>,
        ) -> ::std::os::raw::c_int {
            self.inner.auth_credentials(
                browser,
                origin_url,
                is_proxy,
                host,
                port,
                realm,
                scheme,
                callback,
            )
        }

        fn on_certificate_error(
            &self,
            browser: Option<&mut Browser>,
            cert_error: Errorcode,
            request_url: Option<&CefString>,
            ssl_info: Option<&mut Sslinfo>,
            callback: Option<&mut Callback>,
        ) -> ::std::os::raw::c_int {
            self.inner.on_certificate_error(
                browser,
                cert_error,
                request_url,
                ssl_info,
                callback,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn host_extraction_handles_schemes_ports_userinfo_and_ipv6() {
        assert_eq!(
            extract_host("HTTPS://Ads.DoubleClick.NET:443/tag.js?x=1").as_deref(),
            Some("ads.doubleclick.net")
        );
        assert_eq!(
            extract_host("http://user:pw@tracker.example.com:8080/p").as_deref(),
            Some("tracker.example.com")
        );
        assert_eq!(
            extract_host("https://[::1]:8443/script.js").as_deref(),
            Some("[::1]")
        );
        assert_eq!(extract_host("data:text/javascript,1"), None);
        assert_eq!(extract_host("chrome://settings"), None);
    }

    #[test]
    fn blocks_subresources_respects_main_frame_and_site_exceptions_and_counts_per_tab() {
        let _guard = TEST_LOCK.lock().unwrap();
        clear_all();
        configure(
            true,
            vec!["doubleclick.net".into(), "taboola.com".into()],
            vec!["trusted.example.com".into()],
            vec!["allowed.doubleclick.net".into()],
        );
        assert!(is_enabled());

        register_tab(101, "tab-a");
        update_tab_url(101, "https://news.example.org/story", true);

        // Main-frame navigation is never blocked.
        assert_eq!(
            evaluate_request(101, "https://doubleclick.net/", None, true),
            None
        );

        // Exception subdomain beats blocked parent domain.
        assert_eq!(
            evaluate_request(101, "https://cdn.allowed.doubleclick.net/sdk.js", None, false),
            None
        );

        // Sub-resource on blocked domain is cancelled and increments tab counter.
        assert_eq!(
            evaluate_request(101, "https://pubads.g.doubleclick.net/gampad", None, false),
            Some((Some("tab-a".into()), 1, "doubleclick.net".into()))
        );
        assert_eq!(
            evaluate_request(101, "https://cdn.taboola.com/libtrc/loader.js", None, false),
            Some((Some("tab-a".into()), 2, "taboola.com".into()))
        );

        // Lookalike suffix is not blocked.
        assert_eq!(
            evaluate_request(101, "https://notdoubleclick.net/app.js", None, false),
            None
        );

        // Navigating to an allowed site resets counter and pauses blocking for that site.
        update_tab_url(101, "https://sub.trusted.example.com/page", true);
        assert_eq!(
            evaluate_request(101, "https://pubads.g.doubleclick.net/gampad", None, false),
            None
        );

        // Navigating to a hostless URL (about:blank) clears stale allowed page_host.
        update_tab_url(101, "about:blank", true);
        assert_eq!(
            evaluate_request(101, "https://doubleclick.net/pixel", None, false),
            Some((Some("tab-a".into()), 1, "doubleclick.net".into()))
        );

        // Navigating back to a normal site resumes blocking from count 1.
        update_tab_url(101, "https://other.example.org/", true);
        assert_eq!(
            evaluate_request(101, "https://doubleclick.net/pixel", None, false),
            Some((Some("tab-a".into()), 1, "doubleclick.net".into()))
        );

        // Disabling stops blocking immediately.
        configure(false, vec!["doubleclick.net".into()], Vec::new(), Vec::new());
        assert!(!is_enabled());
        assert_eq!(
            evaluate_request(101, "https://doubleclick.net/pixel", None, false),
            None
        );

        forget_browser(101);
        clear_all();
    }

    #[test]
    fn update_tab_url_signals_reset_only_when_clearing_nonzero_count() {
        let _guard = TEST_LOCK.lock().unwrap();
        clear_all();
        configure(
            true,
            vec!["doubleclick.net".into()],
            vec!["trusted.example.com".into()],
            Vec::new(),
        );

        register_tab(202, "tab-reset");
        // Initial navigation with zero prior blocks does not emit a redundant reset.
        assert_eq!(
            update_tab_url_inner(202, "https://news.example.org/", true),
            None
        );

        // Block one sub-resource on the page.
        assert_eq!(
            evaluate_request(202, "https://doubleclick.net/ad.js", None, false),
            Some((Some("tab-reset".into()), 1, "doubleclick.net".into()))
        );

        // Non-reset URL update keeps the counter intact and emits no reset.
        assert_eq!(
            update_tab_url_inner(202, "https://news.example.org/#section", false),
            None
        );

        // Main-frame navigation to a clean/allowlisted page resets count to 0 and signals reset.
        assert_eq!(
            update_tab_url_inner(202, "https://trusted.example.com/", true).as_deref(),
            Some("tab-reset")
        );

        // Subsequent clean navigation has count 0 already, so no redundant reset is emitted.
        assert_eq!(
            update_tab_url_inner(202, "https://clean.example.org/", true),
            None
        );

        forget_browser(202);
        clear_all();
    }
}
