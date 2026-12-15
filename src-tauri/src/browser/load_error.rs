//! Machine-readable reasons for a failed page load and for an auth challenge, from each
//! engine's native error. Pure: the platform bridges feed it codes and act on the answer.

use crate::browser::model::BrowserChallengeKind;
use std::time::Duration;

/// Why a page did not load. The UI branches on [`LoadErrorCode::as_str`], never on the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadErrorCode {
    Dns,
    ConnectionRefused,
    Timeout,
    Offline,
    Tls,
    /// App Transport Security refused a plain-http load (macOS).
    Ats,
    NotFound,
    Network,
}

impl LoadErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dns => "dns",
            Self::ConnectionRefused => "connection-refused",
            Self::Timeout => "timeout",
            Self::Offline => "offline",
            Self::Tls => "tls",
            Self::Ats => "ats",
            Self::NotFound => "not-found",
            Self::Network => "network",
        }
    }

    /// The message shown next to the code, for logs and the pane's error panel.
    pub fn message(self, url: &str) -> String {
        let reason = match self {
            Self::Dns => "the server's address could not be found",
            Self::ConnectionRefused => "the server refused the connection",
            Self::Timeout => "the server took too long to respond",
            Self::Offline => "the computer is offline",
            Self::Tls => "the secure connection failed",
            Self::Ats => "the connection is not secure enough for this app",
            Self::NotFound => "the file was not found",
            Self::Network => "a network error occurred",
        };
        format!("Failed to load {url}: {reason}")
    }
}

pub const NSURL_ERROR_DOMAIN: &str = "NSURLErrorDomain";
pub const WEBKIT_ERROR_DOMAIN: &str = "WebKitErrorDomain";

/// Maps a WebKit (macOS) navigation error to a load error code. `None` is a failure the user
/// must not see: a cancelled or superseded load (-999) or a load WebKit handed to a download
/// or a policy decision (WebKitErrorDomain 102, "frame load interrupted").
pub fn map_nsurl_error(domain: &str, code: i64) -> Option<LoadErrorCode> {
    match domain {
        NSURL_ERROR_DOMAIN => Some(match code {
            -999 => return None,
            -1003 | -1006 => LoadErrorCode::Dns,
            -1004 => LoadErrorCode::ConnectionRefused,
            -1001 => LoadErrorCode::Timeout,
            -1009 | -1018 | -1020 => LoadErrorCode::Offline,
            -1206..=-1200 => LoadErrorCode::Tls,
            -1022 => LoadErrorCode::Ats,
            -1100 => LoadErrorCode::NotFound,
            _ => LoadErrorCode::Network,
        }),
        // 102: frame load interrupted. 204: a plug-in (media, PDF) handles the load itself.
        WEBKIT_ERROR_DOMAIN if code == 102 || code == 204 => None,
        _ => Some(LoadErrorCode::Network),
    }
}

/// WebView2 `COREWEBVIEW2_WEB_ERROR_STATUS` of a failed `NavigationCompleted` (Windows), with
/// the HTTP status of its response when the runtime reports one. `None` is a cancelled or
/// superseded load, an auth response the user dismissed, or any load the server answered (an
/// HTTP 4xx/5xx page): the page it sent stands.
pub fn map_webview2_error(status: i32, http_status: Option<i32>) -> Option<LoadErrorCode> {
    if http_status.is_some_and(|code| code > 0) {
        return None;
    }
    Some(match status {
        // OPERATION_CANCELED, VALID_AUTHENTICATION_CREDENTIALS_REQUIRED, VALID_PROXY_AUTHENTICATION_REQUIRED.
        14 | 17 | 18 => return None,
        // CERTIFICATE_COMMON_NAME_IS_INCORRECT ..= CERTIFICATE_IS_INVALID.
        1..=5 => LoadErrorCode::Tls,
        7 => LoadErrorCode::Timeout,
        11 => LoadErrorCode::Offline,
        12 => LoadErrorCode::ConnectionRefused,
        13 => LoadErrorCode::Dns,
        _ => LoadErrorCode::Network,
    })
}

pub const WEBKITGTK_NETWORK_ERROR_DOMAIN: &str = "WebKitNetworkError";
pub const WEBKITGTK_POLICY_ERROR_DOMAIN: &str = "WebKitPolicyError";
pub const WEBKITGTK_PLUGIN_ERROR_DOMAIN: &str = "WebKitPluginError";
pub const GIO_ERROR_DOMAIN: &str = "g-io-error-quark";
pub const GIO_RESOLVER_ERROR_DOMAIN: &str = "g-resolver-error-quark";
pub const GIO_TLS_ERROR_DOMAIN: &str = "g-tls-error-quark";

/// Maps a WebKitGTK `load-failed` error (Linux) by its GError domain name and code. `None` is a
/// cancelled load or one WebKit handed to a download or a policy decision.
pub fn map_webkitgtk_error(domain: &str, code: i32) -> Option<LoadErrorCode> {
    Some(match (domain, code) {
        // WEBKIT_NETWORK_ERROR_CANCELLED, WEBKIT_POLICY_ERROR_FRAME_LOAD_INTERRUPTED_BY_POLICY_CHANGE,
        // G_IO_ERROR_CANCELLED, WEBKIT_PLUGIN_ERROR_WILL_HANDLE_LOAD (media, PDF).
        (WEBKITGTK_NETWORK_ERROR_DOMAIN, 302)
        | (WEBKITGTK_POLICY_ERROR_DOMAIN, 102)
        | (GIO_ERROR_DOMAIN, 19)
        | (WEBKITGTK_PLUGIN_ERROR_DOMAIN, 204) => return None,
        (WEBKITGTK_NETWORK_ERROR_DOMAIN, 303) | (GIO_ERROR_DOMAIN, 1) => LoadErrorCode::NotFound,
        (GIO_ERROR_DOMAIN, 24) => LoadErrorCode::Timeout,
        (GIO_ERROR_DOMAIN, 28) | (GIO_RESOLVER_ERROR_DOMAIN, _) => LoadErrorCode::Dns,
        (GIO_ERROR_DOMAIN, 38) => LoadErrorCode::Offline,
        (GIO_ERROR_DOMAIN, 39) => LoadErrorCode::ConnectionRefused,
        (GIO_TLS_ERROR_DOMAIN, _) => LoadErrorCode::Tls,
        _ => LoadErrorCode::Network,
    })
}

/// The realm a `WWW-Authenticate` challenge names (`Basic realm="Staging"`), if any.
pub fn auth_header_realm(header: &str) -> Option<String> {
    // ASCII lowercasing keeps byte offsets, so `start` indexes the original header.
    let start = header.to_ascii_lowercase().find("realm=")? + "realm=".len();
    let rest = &header[start..];
    let value = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split([',', ' ']).next()?,
    };
    (!value.is_empty()).then(|| value.to_string())
}

/// The host a challenge names, from the request URL (the URL itself when it has none).
pub fn challenge_host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_string))
        .unwrap_or_else(|| url.to_string())
}

/// How long a challenge waits for the user before it is cancelled. A completion handler that
/// is never called would stall the tab's networking.
pub const CHALLENGE_TIMEOUT: Duration = Duration::from_secs(120);

/// Emitted with a [`BrowserChallengeClosed`] once a challenge is over (answered, timed out or
/// cancelled), so the pane drops its prompt.
pub const BROWSER_CHALLENGE_CLOSED_EVENT: &str = "browser_challenge_closed";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserChallengeClosed {
    pub browser_id: String,
    pub challenge_id: String,
}

/// Which challenge an authentication method asks the user about. `None` keeps the engine's
/// default handling (client certificates, Negotiate, form auth).
pub fn challenge_kind(authentication_method: &str) -> Option<BrowserChallengeKind> {
    match authentication_method {
        "NSURLAuthenticationMethodServerTrust" => Some(BrowserChallengeKind::Certificate),
        "NSURLAuthenticationMethodHTTPBasic"
        | "NSURLAuthenticationMethodHTTPDigest"
        | "NSURLAuthenticationMethodNTLM"
        | "NSURLAuthenticationMethodDefault" => Some(BrowserChallengeKind::Credentials),
        _ => None,
    }
}

/// A challenge id names its tab, so an answer for another tab is refused before it is taken.
pub fn challenge_id(browser_id: &str) -> String {
    format!("{browser_id}:{}", uuid::Uuid::new_v4())
}

pub fn challenge_belongs_to(challenge_id: &str, browser_id: &str) -> bool {
    challenge_id
        .strip_prefix(browser_id)
        .is_some_and(|rest| rest.starts_with(':'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nsurl_errors_map_to_codes() {
        let table = [
            (-1003, Some(LoadErrorCode::Dns)),
            (-1004, Some(LoadErrorCode::ConnectionRefused)),
            (-1001, Some(LoadErrorCode::Timeout)),
            (-1009, Some(LoadErrorCode::Offline)),
            (-1200, Some(LoadErrorCode::Tls)),
            (-1202, Some(LoadErrorCode::Tls)),
            (-1206, Some(LoadErrorCode::Tls)),
            (-1022, Some(LoadErrorCode::Ats)),
            (-1100, Some(LoadErrorCode::NotFound)),
            (-1005, Some(LoadErrorCode::Network)),
            (-999, None),
        ];
        for (code, expected) in table {
            assert_eq!(
                map_nsurl_error(NSURL_ERROR_DOMAIN, code),
                expected,
                "{code}"
            );
        }
    }

    #[test]
    fn webview2_error_statuses_map_to_codes() {
        let table = [
            (13, Some(LoadErrorCode::Dns)),
            (12, Some(LoadErrorCode::ConnectionRefused)),
            (7, Some(LoadErrorCode::Timeout)),
            (11, Some(LoadErrorCode::Offline)),
            (1, Some(LoadErrorCode::Tls)),
            (2, Some(LoadErrorCode::Tls)),
            (5, Some(LoadErrorCode::Tls)),
            (6, Some(LoadErrorCode::Network)),
            (0, Some(LoadErrorCode::Network)),
            (14, None),
            (17, None),
            (18, None),
        ];
        for (status, expected) in table {
            assert_eq!(map_webview2_error(status, None), expected, "{status}");
        }
    }

    #[test]
    fn webview2_http_error_pages_are_not_load_errors() {
        // A 404/500 page the server sent arrives as a failed navigation with its HTTP status.
        assert_eq!(map_webview2_error(0, Some(404)), None);
        assert_eq!(map_webview2_error(6, Some(500)), None);
        assert_eq!(map_webview2_error(13, Some(0)), Some(LoadErrorCode::Dns));
    }

    #[test]
    fn plugin_handled_loads_are_not_load_errors() {
        assert_eq!(map_nsurl_error(WEBKIT_ERROR_DOMAIN, 204), None);
        assert_eq!(
            map_webkitgtk_error(WEBKITGTK_PLUGIN_ERROR_DOMAIN, 204),
            None
        );
        assert_eq!(
            map_webkitgtk_error(WEBKITGTK_PLUGIN_ERROR_DOMAIN, 201),
            Some(LoadErrorCode::Network)
        );
    }

    #[test]
    fn challenge_closed_payload_matches_the_ui_contract() {
        let closed = BrowserChallengeClosed {
            browser_id: "b1".into(),
            challenge_id: "b1:c".into(),
        };
        assert_eq!(
            serde_json::to_value(&closed).unwrap(),
            serde_json::json!({ "browserId": "b1", "challengeId": "b1:c" })
        );
    }

    #[test]
    fn webkitgtk_errors_map_to_codes() {
        let table = [
            (GIO_RESOLVER_ERROR_DOMAIN, 0, Some(LoadErrorCode::Dns)),
            (GIO_ERROR_DOMAIN, 28, Some(LoadErrorCode::Dns)),
            (GIO_ERROR_DOMAIN, 39, Some(LoadErrorCode::ConnectionRefused)),
            (GIO_ERROR_DOMAIN, 24, Some(LoadErrorCode::Timeout)),
            (GIO_ERROR_DOMAIN, 38, Some(LoadErrorCode::Offline)),
            (GIO_TLS_ERROR_DOMAIN, 3, Some(LoadErrorCode::Tls)),
            (
                WEBKITGTK_NETWORK_ERROR_DOMAIN,
                303,
                Some(LoadErrorCode::NotFound),
            ),
            (
                WEBKITGTK_NETWORK_ERROR_DOMAIN,
                399,
                Some(LoadErrorCode::Network),
            ),
            (WEBKITGTK_NETWORK_ERROR_DOMAIN, 302, None),
            (WEBKITGTK_POLICY_ERROR_DOMAIN, 102, None),
            (
                WEBKITGTK_POLICY_ERROR_DOMAIN,
                101,
                Some(LoadErrorCode::Network),
            ),
            (GIO_ERROR_DOMAIN, 19, None),
        ];
        for (domain, code, expected) in table {
            assert_eq!(
                map_webkitgtk_error(domain, code),
                expected,
                "{domain} {code}"
            );
        }
    }

    #[test]
    fn auth_headers_name_their_realm() {
        assert_eq!(
            auth_header_realm(r#"Basic realm="Staging", charset="UTF-8""#).as_deref(),
            Some("Staging")
        );
        assert_eq!(
            auth_header_realm("Digest REALM=intranet, nonce=1").as_deref(),
            Some("intranet")
        );
        assert_eq!(auth_header_realm("Basic"), None);
        assert_eq!(
            challenge_host("https://user.example.com:8443/a"),
            "user.example.com"
        );
    }

    #[test]
    fn webkit_policy_interruptions_are_not_load_errors() {
        assert_eq!(map_nsurl_error(WEBKIT_ERROR_DOMAIN, 102), None);
        assert_eq!(
            map_nsurl_error(WEBKIT_ERROR_DOMAIN, 101),
            Some(LoadErrorCode::Network)
        );
    }

    #[test]
    fn codes_match_the_ui_contract() {
        let codes: Vec<_> = [
            LoadErrorCode::Dns,
            LoadErrorCode::ConnectionRefused,
            LoadErrorCode::Timeout,
            LoadErrorCode::Offline,
            LoadErrorCode::Tls,
            LoadErrorCode::Ats,
            LoadErrorCode::NotFound,
            LoadErrorCode::Network,
        ]
        .iter()
        .map(|code| code.as_str())
        .collect();
        assert_eq!(
            codes,
            [
                "dns",
                "connection-refused",
                "timeout",
                "offline",
                "tls",
                "ats",
                "not-found",
                "network"
            ]
        );
    }

    #[test]
    fn auth_methods_pick_the_challenge_kind() {
        assert_eq!(
            challenge_kind("NSURLAuthenticationMethodServerTrust"),
            Some(BrowserChallengeKind::Certificate)
        );
        assert_eq!(
            challenge_kind("NSURLAuthenticationMethodHTTPBasic"),
            Some(BrowserChallengeKind::Credentials)
        );
        assert_eq!(
            challenge_kind("NSURLAuthenticationMethodClientCertificate"),
            None
        );
    }

    #[test]
    fn challenge_ids_are_scoped_to_their_tab() {
        let id = challenge_id("b1");
        assert!(challenge_belongs_to(&id, "b1"));
        assert!(!challenge_belongs_to(&id, "b"));
        assert!(!challenge_belongs_to(&id, "b12"));
    }
}
