use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde_json::json;
use url::Url;

use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq)]
pub enum BrowserError {
    #[error("Browser not found: {0}")]
    NotFound(String),
    #[error("Webview not found for browser session: {0}")]
    WebviewNotFound(String),
    #[error("Invalid URL: {0}")]
    InvalidUrl(String),
    #[error("Scheme denied for URL: {0} (only http, https, and about:blank allowed)")]
    SchemeDenied(String),
    #[error("Invalid bounds provided")]
    InvalidBounds,
    #[error("Unsupported profile: {0}")]
    UnsupportedProfile(String),
    #[error("Failed to create browser webview: {0}")]
    CreateFailed(String),
    #[error("Navigation failed: {0}")]
    NavigationFailed(String),
    #[error("History navigation failed: {0}")]
    HistoryFailed(String),
    #[error("Find in page failed: {0}")]
    FindFailed(String),
    #[error("Browser download failed: {0}")]
    DownloadFailed(String),
    #[error("Browser download cancelled")]
    DownloadCancelled,
    #[error("Cookie import failed: {0}")]
    CookieImport(String),
    #[error("Failed to close browser: {0}")]
    CloseFailed(String),
    #[error("Platform unsupported: {0}")]
    PlatformUnsupported(String),
    /// A typed automation limit (`as_token()` is the wire reason): a frame the engine cannot
    /// enter, a frame origin without a grant, an engine too old for the tool, a system webview.
    #[error("Unsupported: {0}")]
    AutomationUnsupported(crate::browser::agent::limits::AutomationLimit),
    #[error("Browser automation snapshot is stale")]
    AutomationSnapshotStale,
    #[error("Browser automation element not found: {0}")]
    AutomationTargetNotFound(String),
    #[error("Browser automation failed: {0}")]
    AutomationFailed(String),
    #[error("Browser CLI unavailable: {0}")]
    CliUnavailable(String),
    /// A page call timed out while the page showed a JavaScript dialog nobody answered (no
    /// dialog policy was set). `kind` is `alert`, `confirm`, `prompt` or `beforeunload`.
    #[error("A JavaScript {kind} dialog is blocking the page: {message}")]
    DialogBlocking { kind: String, message: String },
    /// The controller's authority ended or changed while its request ran.
    #[error("{0}")]
    Authority(crate::browser::agent::AuthorityError),
    #[error("Internal browser error: {0}")]
    Internal(String),
}

impl From<BrowserError> for IpcError {
    fn from(error: BrowserError) -> Self {
        let message = error.to_string();
        let code = match error {
            BrowserError::NotFound(_) => IpcErrorCode::BrowserNotFound,
            BrowserError::WebviewNotFound(_) => IpcErrorCode::WebviewNotFound,
            BrowserError::InvalidUrl(_) => IpcErrorCode::BrowserUrlInvalid,
            BrowserError::SchemeDenied(_) => IpcErrorCode::BrowserUrlSchemeDenied,
            BrowserError::InvalidBounds => IpcErrorCode::BrowserBoundsInvalid,
            BrowserError::UnsupportedProfile(_) => IpcErrorCode::InvalidArgument,
            BrowserError::CreateFailed(_) => IpcErrorCode::BrowserCreateFailed,
            BrowserError::NavigationFailed(_) => IpcErrorCode::BrowserNavigationFailed,
            BrowserError::HistoryFailed(_) => IpcErrorCode::BrowserHistoryFailed,
            BrowserError::FindFailed(_) => IpcErrorCode::BrowserFindFailed,
            BrowserError::DownloadCancelled => IpcErrorCode::BrowserDownloadCancelled,
            BrowserError::DownloadFailed(_) => IpcErrorCode::BrowserDownloadFailed,
            BrowserError::CookieImport(_) => IpcErrorCode::BrowserCookieImportFailed,
            BrowserError::CloseFailed(_) => IpcErrorCode::BrowserCloseFailed,
            BrowserError::AutomationSnapshotStale => IpcErrorCode::BrowserStaleRef,
            BrowserError::AutomationTargetNotFound(_) => IpcErrorCode::BrowserInvalidReference,
            BrowserError::AutomationFailed(_) => IpcErrorCode::BrowserAutomationFailed,
            BrowserError::CliUnavailable(_) => IpcErrorCode::BrowserCliUnavailable,
            // The dialog's type and text, so the caller can answer it or set a policy.
            BrowserError::DialogBlocking {
                kind,
                message: text,
            } => {
                return Self::new(IpcErrorCode::BrowserDialogBlocking, message)
                    .with_details(json!({ "type": kind, "message": text }));
            }
            BrowserError::PlatformUnsupported(_) => IpcErrorCode::Unsupported,
            // The typed reason, so a caller tells an old engine from a frame it may not enter.
            BrowserError::AutomationUnsupported(limit) => {
                return Self::new(IpcErrorCode::Unsupported, message)
                    .with_details(json!({ "reason": limit.as_token() }));
            }
            BrowserError::Internal(_) => IpcErrorCode::InternalError,
            // Keeps the authority code and details (pairing command, epochs, tool).
            BrowserError::Authority(error) => return Self::from(error),
        };
        Self::new(code, message)
    }
}

/// Chrome major sent by WebView2 when the runtime version cannot be read.
const FALLBACK_CHROME_MAJOR: &str = "133";
/// Safari release advertised by the WebKit engines (WKWebView, WebKitGTK).
const SAFARI_VERSION: &str = "18.0";

pub fn system_user_agent(webview_version: Option<&str>) -> String {
    if cfg!(target_os = "windows") {
        windows_user_agent(webview_version)
    } else if cfg!(target_os = "linux") {
        linux_user_agent(
            linux_arch_token(),
            linux_display_server_token(
                std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
                std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
                std::env::var("DISPLAY").ok().as_deref(),
            ),
        )
    } else {
        macos_user_agent()
    }
}

pub fn macos_user_agent() -> String {
    format!(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{SAFARI_VERSION} Safari/605.1.15"
    )
}

/// Chrome UA with the WebView2 runtime's major (`131.0.2903.112` -> `Chrome/131.0.0.0`).
pub fn windows_user_agent(webview_version: Option<&str>) -> String {
    let major = webview_version
        .and_then(|version| version.trim().split('.').next())
        .filter(|major| !major.is_empty() && major.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(FALLBACK_CHROME_MAJOR);
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    )
}

/// Real target architecture, so an aarch64 host does not claim x86_64.
fn linux_arch_token() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        std::env::consts::ARCH
    }
}

/// Wayland sessions must not be advertised as X11, and vice versa.
fn linux_display_server_token(
    session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
) -> &'static str {
    let session_type = session_type
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    match session_type.as_deref() {
        Some("wayland") => "Wayland",
        Some("x11") => "X11",
        _ if wayland_display.is_some_and(|value| !value.trim().is_empty()) => "Wayland",
        _ if display.is_some_and(|value| !value.trim().is_empty()) => "X11",
        _ => "X11",
    }
}

/// WebKitGTK's own UA shape: Safari, no Chrome token.
fn linux_user_agent(arch: &str, display_server: &str) -> String {
    format!(
        "Mozilla/5.0 ({display_server}; Linux {arch}) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{SAFARI_VERSION} Safari/605.1.15"
    )
}

const MAX_URL_LENGTH_BYTES: usize = 8192;

/// File extensions a local `file://` URL may open.
const LOCAL_FILE_EXTENSIONS: &[&str] = &[
    "html", "htm", "xhtml", "pdf", "png", "jpg", "jpeg", "gif", "webp", "txt", "md", "json",
];

/// Security boundary context distinguishing local desktop execution from
/// remote paired/web gateway execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowserSecurityContext {
    /// Local desktop execution (Tauri GUI window).
    #[default]
    Local,
    /// Remote client execution (Axum gateway / WebSockets).
    Remote,
}

pub fn validate_url(url_str: &str) -> Result<String, BrowserError> {
    validate_url_with_context(url_str, BrowserSecurityContext::Local)
}

pub fn validate_url_remote(url_str: &str) -> Result<String, BrowserError> {
    validate_url_with_context(url_str, BrowserSecurityContext::Remote)
}

pub fn validate_url_with_context(
    url_str: &str,
    context: BrowserSecurityContext,
) -> Result<String, BrowserError> {
    let trimmed = url_str.trim();
    if trimmed.is_empty() {
        return Ok("about:blank".to_string());
    }
    if trimmed == "about:blank" {
        return Ok(trimmed.to_string());
    }
    if trimmed.len() > MAX_URL_LENGTH_BYTES {
        return Err(BrowserError::InvalidUrl(format!(
            "URL exceeds the maximum length of {MAX_URL_LENGTH_BYTES} bytes"
        )));
    }

    let parsed = Url::parse(trimmed).map_err(|e| BrowserError::InvalidUrl(e.to_string()))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(BrowserError::InvalidUrl(
            "URLs with embedded credentials (user:password@host) are not allowed".to_string(),
        ));
    }
    match parsed.scheme() {
        "http" | "https" => Ok(parsed.to_string()),
        "about" if parsed.path() == "blank" => Ok("about:blank".to_string()),
        "file" => {
            // T15 Policy Option A: Local-only file scheme allowance for HTML documents.
            // 1. Strictly forbidden in remote/non-local contexts.
            if context == BrowserSecurityContext::Remote {
                return Err(BrowserError::SchemeDenied(parsed.to_string()));
            }
            // 2. Localhost or empty host only; remote SMB/UNC file URLs are rejected.
            let host_is_local = matches!(parsed.host_str(), None | Some("") | Some("localhost"));
            if !host_is_local {
                return Err(BrowserError::SchemeDenied(parsed.to_string()));
            }
            // 3. Document scope constraint: only markup, PDF, raster images and plain text
            // the webview renders inline. SVG is excluded because it can run script.
            // Sensitive system files (/etc/passwd, keys, shell scripts) are rejected.
            let path_lower = parsed.path().to_ascii_lowercase();
            let viewable = path_lower
                .rsplit_once('.')
                .is_some_and(|(_, ext)| LOCAL_FILE_EXTENSIONS.contains(&ext));
            if !viewable {
                return Err(BrowserError::SchemeDenied(parsed.to_string()));
            }

            Ok(parsed.to_string())
        }
        _ => Err(BrowserError::SchemeDenied(parsed.to_string())),
    }
}

#[cfg(test)]
mod security_contract_tests {
    use super::*;

    #[test]
    fn test_validate_url_rejects_embedded_credentials_and_overlong_urls() {
        let credentialed = validate_url("https://user:password@github.com/repo");
        assert!(matches!(credentialed, Err(BrowserError::InvalidUrl(_))));
        let username_only = validate_url("https://user@github.com");
        assert!(matches!(username_only, Err(BrowserError::InvalidUrl(_))));

        let overlong = format!("https://example.com/{}", "a".repeat(9000));
        assert!(matches!(
            validate_url(&overlong),
            Err(BrowserError::InvalidUrl(_))
        ));

        // Normal URLs still validate.
        assert_eq!(
            validate_url("https://example.com/path").unwrap(),
            "https://example.com/path"
        );
    }

    #[test]
    fn test_validate_url_local_file_policy() {
        assert_eq!(
            validate_url("file:///tmp/x.html").unwrap(),
            "file:///tmp/x.html"
        );
        assert_eq!(
            validate_url("file:///Users/name/doc.htm").unwrap(),
            "file:///Users/name/doc.htm"
        );
        // WHATWG URL canonicalization: file://localhost/path deliberately normalizes to
        // no-authority file:///path to guarantee consistent local webview origin semantics.
        assert_eq!(
            validate_url("file://localhost/tmp/app.xhtml").unwrap(),
            "file:///tmp/app.xhtml"
        );
        assert_eq!(
            validate_url("file://localhost/tmp/app.xhtml").unwrap(),
            validate_url("file:///tmp/app.xhtml").unwrap()
        );

        // Remote host file URL is denied even in local context
        assert!(matches!(
            validate_url("file://remote-server.invalid/path/x.html"),
            Err(BrowserError::SchemeDenied(_))
        ));

        // Non-HTML files denied
        assert!(matches!(
            validate_url("file:///etc/passwd"),
            Err(BrowserError::SchemeDenied(_))
        ));
        assert!(matches!(
            validate_url("file:///tmp/payload.sh"),
            Err(BrowserError::SchemeDenied(_))
        ));

        // Remote context strictly denies file:// scheme
        assert!(matches!(
            validate_url_with_context("file:///tmp/x.html", BrowserSecurityContext::Remote),
            Err(BrowserError::SchemeDenied(_))
        ));
        assert!(matches!(
            validate_url_remote("file:///tmp/x.html"),
            Err(BrowserError::SchemeDenied(_))
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_file_viewable_types() {
        for url in [
            "file:///tmp/a.pdf",
            "file:///tmp/a.PNG",
            "file:///tmp/a.jpg",
            "file:///tmp/a.jpeg",
            "file:///tmp/a.gif",
            "file:///tmp/a.webp",
            "file:///tmp/a.txt",
            "file:///tmp/README.md",
            "file:///tmp/data.json",
        ] {
            assert!(validate_url(url).is_ok(), "{url} should be allowed");
        }
        for url in [
            "file:///tmp/a.sh",
            "file:///tmp/a.svg",
            "file:///tmp/a",
            "file:///tmp.pdf/a",
            "file:///Users/me/.ssh/id_ed25519",
        ] {
            assert!(
                matches!(validate_url(url), Err(BrowserError::SchemeDenied(_))),
                "{url} should be denied"
            );
        }
        assert!(matches!(
            validate_url_remote("file:///tmp/a.pdf"),
            Err(BrowserError::SchemeDenied(_))
        ));
        assert!(matches!(
            validate_url("file://remote-server.invalid/a.pdf"),
            Err(BrowserError::SchemeDenied(_))
        ));
    }

    #[test]
    fn test_linux_user_agent_reports_target_arch() {
        #[cfg(target_arch = "aarch64")]
        assert_eq!(linux_arch_token(), "aarch64");
        #[cfg(target_arch = "x86_64")]
        assert_eq!(linux_arch_token(), "x86_64");
        assert_eq!(linux_arch_token(), std::env::consts::ARCH);

        let ua = linux_user_agent(linux_arch_token(), "X11");
        assert!(
            ua.contains(&format!("(X11; Linux {})", std::env::consts::ARCH)),
            "unexpected Linux user agent: {ua}"
        );
        assert!(!ua.contains("Chrome/"));
        assert!(
            ua.contains("AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15")
        );
    }

    #[test]
    fn test_linux_user_agent_reports_real_display_server() {
        assert_eq!(
            linux_display_server_token(Some("wayland"), None, Some(":0")),
            "Wayland"
        );
        assert_eq!(
            linux_display_server_token(Some("x11"), Some("/run/user/1000/wayland-0"), None),
            "X11"
        );
        assert_eq!(
            linux_display_server_token(Some("  Wayland "), None, None),
            "Wayland"
        );
        assert_eq!(
            linux_display_server_token(Some("tty"), Some("/run/user/1000/wayland-0"), None),
            "Wayland"
        );
        assert_eq!(linux_display_server_token(None, None, Some(":0")), "X11");
        assert_eq!(linux_display_server_token(None, None, None), "X11");
        assert_eq!(
            linux_display_server_token(Some(""), Some(""), Some("")),
            "X11"
        );

        assert_eq!(
            linux_user_agent("aarch64", "Wayland"),
            "Mozilla/5.0 (Wayland; Linux aarch64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15"
        );
        assert_eq!(
            linux_user_agent("x86_64", "X11"),
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15"
        );
    }
}

#[cfg(test)]
mod conversion_tests {
    use super::*;

    #[test]
    fn test_browser_error_conversion_maps_to_recovery_codes() {
        let stale_err = IpcError::from(BrowserError::AutomationSnapshotStale);
        assert_eq!(stale_err.code, IpcErrorCode::BrowserStaleRef);
        assert_eq!(
            serde_json::to_string(&stale_err.code).unwrap(),
            "\"BROWSER_STALE_REF\""
        );

        let not_found_ref = IpcError::from(BrowserError::AutomationTargetNotFound("e-1".into()));
        assert_eq!(not_found_ref.code, IpcErrorCode::BrowserInvalidReference);
        assert_eq!(
            serde_json::to_string(&not_found_ref.code).unwrap(),
            "\"BROWSER_INVALID_REFERENCE\""
        );

        let not_found_browser = IpcError::from(BrowserError::NotFound("b-1".into()));
        assert_eq!(not_found_browser.code, IpcErrorCode::BrowserNotFound);

        let cancelled = IpcError::from(BrowserError::DownloadCancelled);
        assert_eq!(cancelled.code, IpcErrorCode::BrowserDownloadCancelled);
        assert_eq!(
            serde_json::to_string(&cancelled.code).unwrap(),
            "\"BROWSER_DOWNLOAD_CANCELLED\""
        );

        let failed = IpcError::from(BrowserError::DownloadFailed("HTTP 500".into()));
        assert_eq!(failed.code, IpcErrorCode::BrowserDownloadFailed);

        let unsupported = IpcError::from(BrowserError::PlatformUnsupported("linux".into()));
        assert_eq!(unsupported.code, IpcErrorCode::Unsupported);
        assert_eq!(
            serde_json::to_string(&unsupported.code).unwrap(),
            "\"UNSUPPORTED\""
        );

        let profile_err = IpcError::from(BrowserError::UnsupportedProfile("profile-x".into()));
        assert_eq!(profile_err.code, IpcErrorCode::InvalidArgument);
        assert_eq!(
            serde_json::to_string(&profile_err.code).unwrap(),
            "\"INVALID_ARGUMENT\""
        );
        assert!(profile_err.message.contains("profile-x"));
    }

    #[test]
    fn test_browser_authority_error_keeps_its_code_and_details() {
        use crate::browser::agent::{AuthorityError, ControllerId, BROWSER_CONTROLLER_REVOKED};
        let controller = ControllerId::generate();
        let err = IpcError::from(BrowserError::Authority(AuthorityError::Revoked {
            controller,
        }));
        let value = serde_json::to_value(&err).unwrap();
        assert_eq!(value["code"], BROWSER_CONTROLLER_REVOKED);
        assert_eq!(value["details"]["controllerId"], controller.to_string());
    }
}
