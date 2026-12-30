//! One-shot, sealed, signed, memory-only single-site login handoff between paired machines
//! (plan todo 15).
//!
//! Security and privacy invariants:
//! - **Single registrable domain ONLY**: exports cookies and `localStorage` strictly for the
//!   chosen tab's registrable domain (e.g., `app.example.com` -> `example.com`). Cookies or
//!   `localStorage` origins for any other domain are stripped on the sender and rejected with
//!   `LOGIN_HANDOFF_DOMAIN_MISMATCH` if present on the target. IP addresses, `localhost`,
//!   public suffixes, non-http(s) URLs, and private profiles are refused.
//! - **End-to-end sealed & signed direct transfer**: age-encrypted to the target machine's
//!   enrolled vault X25519 recipient (with domain-separated framing) and Ed25519-signed by the
//!   sending machine's vault identity. Sent directly between the two paired machines over the
//!   Machine + Control paired-host channel (direct LAN or Noise-IK E2E relay tunnel) — NEVER
//!   stored on the account service.
//! - **Memory-only, 60-second lifetime, single-use**: zero temp files, zero SQLite writes,
//!   zero logs containing cookies/storage/URLs; plaintext buffers are wrapped in `Zeroizing`
//!   and cleared on `Drop`. Bundle nonces (32 bytes) are tracked in memory until expiry so any
//!   replay is refused with `LOGIN_HANDOFF_REPLAYED`.
//! - **Local OS presence on the sender EVERY time**: before exporting any cookies or storage on
//!   the sending machine, `vault.presence().confirm(...)` must succeed locally (never cached,
//!   never remote-attested).
//! - **Target import, reload & deterministic sign-in verdict**: imports directly in memory into
//!   the matching `profileId`, reloads the tab/URL, and classifies the reload outcome as
//!   `"works"`, `"refused"`, or `"unknown"`. When `"refused"` (e.g. device-bound cookies), the
//!   response explicitly offers `"View live on <machine>"` and `"Sign in with Vault"`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ed25519_dalek::{Signature, VerifyingKey};
use keyferryx_core::crypto::{decrypt as age_decrypt, encrypt as age_encrypt};
use keyferryx_core::identity::{DeviceId, Identity};
use keyferryx_core::presence::PresenceError;
use keyferryx_core::service::broker::DEFAULT_PRESENCE_TIMEOUT;
use keyferryx_core::store::Device;
use parking_lot::{Mutex, RwLock};
use rand::rngs::OsRng;
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use zeroize::{Zeroize, Zeroizing};

pub use ferryx_daemon_client::remote::server::browser_routes::{
    BROWSER_LOGIN_HANDOFF_CAPABILITY, LOGIN_HANDOFF_ROUTE,
};

use crate::browser::state_cookies::{derive_cookie_host_from_url, PersistedCookie};
use crate::remote::headless_browser_backend::HeadlessBrowserBackend;
use ferryx_paired_host_runtime::client::{self as paired_host_client, RequestOptions};
use ferryx_paired_host_runtime::inventory::GrantScope;
use ferryx_paired_host_runtime::service::PairedHostService;
use ferryx_vault::broker_host::VaultBrokerSlot;
use ferryx_vault::device_sync::VaultDeviceIntroV1;
use ferryx_vault::vault_home;
use ferryx_vault::VaultDeviceVerifier;

/// Domain separator prefixing both sealed plaintext and Ed25519 signature preimages.
pub const LOGIN_HANDOFF_DOMAIN: &[u8] = b"ferryx-browser-login-handoff-v1\0";

/// Maximum lifetime of a sealed login handoff bundle (seconds).
pub const LOGIN_HANDOFF_TTL_SECS: i64 = 60;

/// Maximum clock skew tolerated on `issued_at` for incoming bundles (seconds).
const MAX_CLOCK_SKEW_SECS: i64 = 15;

/// Wire version of [`LoginHandoffBundle`].
pub const LOGIN_HANDOFF_BUNDLE_VERSION: u8 = 1;

/// Maximum HTTP request/response body size accepted on `/api/v1/browser/login-handoff`.
pub const LOGIN_HANDOFF_MAX_BODY_BYTES: usize = 512 * 1024;

/// Timeout for a single direct login handoff HTTP exchange (includes target import + reload).
const LOGIN_HANDOFF_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeout for local verified daemon <-> GUI socket handoff export/import calls.
const LOCAL_GUI_BRIDGE_TIMEOUT: Duration = Duration::from_secs(15);

/// Typed error codes surfaced on HTTP, daemon IPC, CLI, and Tauri IPC.
pub const LOGIN_HANDOFF_PRIVATE_REFUSED: &str = "LOGIN_HANDOFF_PRIVATE_REFUSED";
pub const LOGIN_HANDOFF_INVALID_DOMAIN: &str = "LOGIN_HANDOFF_INVALID_DOMAIN";
pub const LOGIN_HANDOFF_PRESENCE_DENIED: &str = "LOGIN_HANDOFF_PRESENCE_DENIED";
pub const LOGIN_HANDOFF_EXPIRED: &str = "LOGIN_HANDOFF_EXPIRED";
pub const LOGIN_HANDOFF_REPLAYED: &str = "LOGIN_HANDOFF_REPLAYED";
pub const LOGIN_HANDOFF_WRONG_TARGET: &str = "LOGIN_HANDOFF_WRONG_TARGET";
pub const LOGIN_HANDOFF_SELF_SIGNED: &str = "LOGIN_HANDOFF_SELF_SIGNED";
pub const LOGIN_HANDOFF_UNTRUSTED_SIGNER: &str = "LOGIN_HANDOFF_UNTRUSTED_SIGNER";
pub const LOGIN_HANDOFF_BAD_SIGNATURE: &str = "LOGIN_HANDOFF_BAD_SIGNATURE";
pub const LOGIN_HANDOFF_DECRYPT_FAILED: &str = "LOGIN_HANDOFF_DECRYPT_FAILED";
pub const LOGIN_HANDOFF_DOMAIN_MISMATCH: &str = "LOGIN_HANDOFF_DOMAIN_MISMATCH";
pub const LOGIN_HANDOFF_FORBIDDEN_TRANSPORT: &str = "LOGIN_HANDOFF_FORBIDDEN_TRANSPORT";
pub const LOGIN_HANDOFF_INVALID_REQUEST: &str = "LOGIN_HANDOFF_INVALID_REQUEST";
pub const LOGIN_HANDOFF_BROKER_UNAVAILABLE: &str = "LOGIN_HANDOFF_BROKER_UNAVAILABLE";
pub const LOGIN_HANDOFF_TARGET_UNSUPPORTED: &str = "LOGIN_HANDOFF_TARGET_UNSUPPORTED";
pub const LOGIN_HANDOFF_BROWSER_UNAVAILABLE: &str = "LOGIN_HANDOFF_BROWSER_UNAVAILABLE";
pub const LOGIN_HANDOFF_NOT_FOUND: &str = "LOGIN_HANDOFF_NOT_FOUND";

/// Read-only script reading `localStorage` entries for the current document origin ONLY.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub const LOCAL_STORAGE_ONLY_DUMP_SCRIPT: &str = r##"(() => {
  const entries = {};
  try {
    for (let i = 0; i < localStorage.length; i++) {
      const k = localStorage.key(i);
      if (k !== null) {
        const v = localStorage.getItem(k);
        if (v !== null) entries[k] = v;
      }
    }
  } catch (_) {}
  return JSON.stringify({
    origin: String(window.location.origin || ""),
    entries,
  });
})()"##;

/// Read-only DOM inspection script run on target after reload to detect auth prompts without
/// reading any field values, page text, or secrets.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub const POST_RELOAD_INSPECT_SCRIPT: &str = r##"(() => {
  let hasPassword = false;
  try {
    const inputs = document.querySelectorAll('input[type="password"]');
    for (const el of inputs) {
      if (!el.disabled) {
        hasPassword = true;
        break;
      }
    }
  } catch (_) {}
  return JSON.stringify({
    finalUrl: String(window.location.href || ""),
    hasPasswordFieldAfterReload: hasPassword,
  });
})()"##;

/// Multi-label public suffixes matching `ferryx_browser::browser::agent::grants` plus standard
/// country-code second-level domains.
const MULTI_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
    "ltd.uk",
    "plc.uk",
    "me.uk",
    "nhs.uk",
    "police.uk",
    "sch.uk",
    "co.uk",
    "org.uk",
    "ac.uk",
    "gov.uk",
    "net.uk",
    "com.au",
    "net.au",
    "org.au",
    "edu.au",
    "gov.au",
    "id.au",
    "asn.au",
    "csiro.au",
    "co.jp",
    "ne.jp",
    "or.jp",
    "ad.jp",
    "ed.jp",
    "gr.jp",
    "lg.jp",
    "ac.jp",
    "go.jp",
    "co.kr",
    "ne.kr",
    "or.kr",
    "go.kr",
    "re.kr",
    "pe.kr",
    "hs.kr",
    "ms.kr",
    "es.kr",
    "sc.kr",
    "kg.kr",
    "ac.kr",
    "co.nz",
    "net.nz",
    "org.nz",
    "gen.nz",
    "school.nz",
    "govt.nz",
    "idv.tw",
    "com.tw",
    "org.tw",
    "net.tw",
    "firm.in",
    "ind.in",
    "gen.in",
    "res.in",
    "co.in",
    "net.in",
    "org.in",
    "com.br",
    "net.br",
    "org.br",
    "com.cn",
    "net.cn",
    "org.cn",
    "com.hk",
    "com.sg",
    "com.mx",
    "com.ar",
    "com.tr",
    "com.ua",
    "co.il",
    "co.za",
    "github.io",
    "gitlab.io",
    "githubusercontent.com",
    "pages.dev",
    "workers.dev",
    "vercel.app",
    "netlify.app",
    "netlify.com",
    "herokuapp.com",
    "appspot.com",
    "web.app",
    "firebaseapp.com",
    "blogspot.com",
    "cloudfront.net",
    "amazonaws.com",
    "s3.amazonaws.com",
    "azurewebsites.net",
    "azurestaticapps.net",
    "cloudapp.net",
    "fly.dev",
    "onrender.com",
    "ngrok.io",
    "ngrok-free.app",
    "ngrok.app",
    "glitch.me",
    "repl.co",
    "replit.dev",
    "surge.sh",
    "now.sh",
    "deno.dev",
    "r2.dev",
    "trycloudflare.com",
    "readthedocs.io",
    "bitbucket.io",
    "wordpress.com",
    "tumblr.com",
    "myshopify.com",
    "azureedge.net",
    "web.core.windows.net",
    "run.app",
    "cloudfunctions.net",
];

const GENERIC_SECOND_LEVEL_LABELS: &[&str] = &[
    "ac", "co", "com", "edu", "gob", "gov", "mil", "net", "nic", "nom", "org",
];

/// Typed errors for login handoff operations. Never embed cookies, storage values, or URLs.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LoginHandoffError {
    #[error("private browsing profiles are refused for login handoff")]
    PrivateRefused,
    #[error("tab URL does not have a valid registrable web domain")]
    InvalidDomain,
    #[error("local OS user presence was not confirmed: {0}")]
    PresenceDenied(String),
    #[error("login handoff bundle has expired (60 s lifetime)")]
    Expired,
    #[error("login handoff bundle nonce has already been used")]
    Replayed,
    #[error("login handoff bundle is addressed to another vault device")]
    WrongTarget,
    #[error("login handoff bundle cannot target or be signed by this same device")]
    SelfSigned,
    #[error("login handoff signer or target is not an active enrolled vault device")]
    UntrustedSigner,
    #[error("login handoff Ed25519 signature verification failed")]
    BadSignature,
    #[error("login handoff bundle could not be decrypted")]
    DecryptFailed,
    #[error("login handoff payload contains data outside the declared registrable domain")]
    DomainMismatch,
    #[error("login handoff requires a paired Machine + Control transport")]
    ForbiddenTransport,
    #[error("invalid login handoff request: {0}")]
    InvalidRequest(String),
    #[error("vault broker is unavailable")]
    BrokerUnavailable,
    #[error("target machine does not support single-site login handoff")]
    TargetUnsupported,
    #[error("browser session is unavailable for login handoff: {0}")]
    BrowserUnavailable(String),
    #[error("browser tab or target host was not found: {0}")]
    NotFound(String),
    #[error("paired host transport failed: {0}")]
    Transport(String),
}

impl LoginHandoffError {
    /// Stable wire error code surfaced on HTTP, daemon IPC, CLI, and Tauri IPC.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::PrivateRefused => LOGIN_HANDOFF_PRIVATE_REFUSED,
            Self::InvalidDomain => LOGIN_HANDOFF_INVALID_DOMAIN,
            Self::PresenceDenied(_) => LOGIN_HANDOFF_PRESENCE_DENIED,
            Self::Expired => LOGIN_HANDOFF_EXPIRED,
            Self::Replayed => LOGIN_HANDOFF_REPLAYED,
            Self::WrongTarget => LOGIN_HANDOFF_WRONG_TARGET,
            Self::SelfSigned => LOGIN_HANDOFF_SELF_SIGNED,
            Self::UntrustedSigner => LOGIN_HANDOFF_UNTRUSTED_SIGNER,
            Self::BadSignature => LOGIN_HANDOFF_BAD_SIGNATURE,
            Self::DecryptFailed => LOGIN_HANDOFF_DECRYPT_FAILED,
            Self::DomainMismatch => LOGIN_HANDOFF_DOMAIN_MISMATCH,
            Self::ForbiddenTransport => LOGIN_HANDOFF_FORBIDDEN_TRANSPORT,
            Self::InvalidRequest(_) => LOGIN_HANDOFF_INVALID_REQUEST,
            Self::BrokerUnavailable => LOGIN_HANDOFF_BROKER_UNAVAILABLE,
            Self::TargetUnsupported => LOGIN_HANDOFF_TARGET_UNSUPPORTED,
            Self::BrowserUnavailable(_) => LOGIN_HANDOFF_BROWSER_UNAVAILABLE,
            Self::NotFound(_) => LOGIN_HANDOFF_NOT_FOUND,
            Self::Transport(_) => "HOST_UNAVAILABLE",
        }
    }

    /// HTTP status returned by `POST /api/v1/browser/login-handoff`.
    #[must_use]
    pub const fn http_status(&self) -> u16 {
        match self {
            Self::ForbiddenTransport
            | Self::PrivateRefused
            | Self::PresenceDenied(_)
            | Self::WrongTarget
            | Self::SelfSigned
            | Self::UntrustedSigner
            | Self::BadSignature
            | Self::DecryptFailed
            | Self::DomainMismatch => 403,
            Self::Expired => 410,
            Self::Replayed => 409,
            Self::InvalidDomain | Self::InvalidRequest(_) => 400,
            Self::NotFound(_) => 404,
            Self::TargetUnsupported => 501,
            Self::BrokerUnavailable | Self::BrowserUnavailable(_) | Self::Transport(_) => 503,
        }
    }
}

/// Returns `true` for private browsing profile ids (`private`, `private-*`, case-insensitive).
#[must_use]
pub fn is_private_profile_id(profile_id: &str) -> bool {
    let lower = profile_id.trim().to_ascii_lowercase();
    lower == "private" || lower.starts_with("private-")
}

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn normalize_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('.').trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 {
        return None;
    }
    if trimmed.starts_with('[') || trimmed.ends_with(']') || trimmed.contains(':') {
        return None;
    }
    if trimmed.parse::<Ipv4Addr>().is_ok() || trimmed.parse::<Ipv6Addr>().is_ok() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return None;
    }
    if lower.split('.').any(|label| !is_valid_dns_label(label)) {
        return None;
    }
    Some(lower)
}

fn matching_public_suffix_labels(labels: &[&str]) -> usize {
    if labels.len() < 2 {
        return labels.len();
    }
    // Check 3-label listed suffixes (e.g. `s3.amazonaws.com`, `web.core.windows.net`).
    for suffix_len in (2..=labels.len().min(4)).rev() {
        let candidate = labels[labels.len() - suffix_len..].join(".");
        if MULTI_LABEL_PUBLIC_SUFFIXES.contains(&candidate.as_str()) {
            return suffix_len;
        }
    }
    // Generic `<generic_2ld>.<cc2>` rule (e.g. `co.uk`, `com.au`, `co.il`, `org.jp`).
    let tld = labels[labels.len() - 1];
    let second = labels[labels.len() - 2];
    if tld.len() == 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && GENERIC_SECOND_LEVEL_LABELS.contains(&second)
    {
        return 2;
    }
    1
}

/// Extracts the canonical lowercase eTLD+1 registrable domain from a hostname.
///
/// Refuses IP literals (IPv4/IPv6), `localhost` / `*.localhost`, single-label hosts,
/// malformed DNS labels, and bare public suffixes (`com`, `co.uk`, `github.io`).
#[must_use]
pub fn extract_registrable_domain(host: &str) -> Option<String> {
    let normalized = normalize_host(host)?;
    let labels: Vec<&str> = normalized.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    let suffix_len = matching_public_suffix_labels(&labels);
    if labels.len() <= suffix_len {
        return None;
    }
    let reg_start = labels.len() - suffix_len - 1;
    Some(labels[reg_start..].join("."))
}

/// Extracts the canonical registrable domain from an `http://` or `https://` URL.
///
/// Refuses non-http(s) schemes, embedded credentials, IP literals, `localhost`, and public suffixes.
pub fn extract_registrable_domain_from_url(raw_url: &str) -> Result<String, LoginHandoffError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(LoginHandoffError::InvalidDomain);
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| LoginHandoffError::InvalidDomain)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(LoginHandoffError::InvalidDomain);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(LoginHandoffError::InvalidDomain);
    }
    let host = parsed.host_str().ok_or(LoginHandoffError::InvalidDomain)?;
    extract_registrable_domain(host).ok_or(LoginHandoffError::InvalidDomain)
}

/// Returns `true` iff `host` belongs strictly to `reg_domain` (exact match or subdomain whose
/// own registrable domain is also `reg_domain`).
#[must_use]
pub fn host_matches_registrable_domain(host: &str, reg_domain: &str) -> bool {
    let Some(canonical_reg) = extract_registrable_domain(reg_domain) else {
        return false;
    };
    if canonical_reg
        != reg_domain
            .trim()
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase()
    {
        return false;
    }
    let Some(normalized_host) = normalize_host(host) else {
        return false;
    };
    let Some(host_reg) = extract_registrable_domain(&normalized_host) else {
        return false;
    };
    if host_reg != canonical_reg {
        return false;
    }
    normalized_host == canonical_reg || normalized_host.ends_with(&format!(".{canonical_reg}"))
}

/// `localStorage` entries captured for one origin inside a single-site login handoff payload.
/// Values are zeroized on drop and redacted from `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OriginLocalStorage {
    pub origin: String,
    pub entries: BTreeMap<String, String>,
}

impl Drop for OriginLocalStorage {
    fn drop(&mut self) {
        self.origin.zeroize();
        for value in self.entries.values_mut() {
            value.zeroize();
        }
        self.entries.clear();
    }
}

impl fmt::Debug for OriginLocalStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OriginLocalStorage")
            .field("entry_count", &self.entries.len())
            .finish_non_exhaustive()
    }
}

fn zeroize_cookie(cookie: &mut PersistedCookie) {
    cookie.name.zeroize();
    cookie.value.zeroize();
    if let Some(domain) = cookie.domain.as_mut() {
        domain.zeroize();
    }
    if let Some(path) = cookie.path.as_mut() {
        path.zeroize();
    }
    if let Some(same_site) = cookie.same_site.as_mut() {
        same_site.zeroize();
    }
}

/// Plaintext single-site login payload sealed inside [`LoginHandoffBundle`].
/// Zeroized on drop and redacted from `Debug` so cookies, storage, and URLs never hit logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginHandoffPayload {
    pub registrable_domain: String,
    pub profile_id: String,
    pub tab_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    pub cookies: Vec<PersistedCookie>,
    #[serde(default)]
    pub local_storage: Vec<OriginLocalStorage>,
}

impl Drop for LoginHandoffPayload {
    fn drop(&mut self) {
        self.registrable_domain.zeroize();
        self.profile_id.zeroize();
        self.tab_url.zeroize();
        for cookie in &mut self.cookies {
            zeroize_cookie(cookie);
        }
        self.cookies.clear();
        self.local_storage.clear();
    }
}

impl fmt::Debug for LoginHandoffPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginHandoffPayload")
            .field("profile_id", &self.profile_id)
            .field("cookie_count", &self.cookies.len())
            .field("local_storage_origins", &self.local_storage.len())
            .finish_non_exhaustive()
    }
}

/// Unfiltered in-memory snapshot returned by [`LoginHandoffBrowserAdapter::export_tab_state`].
/// Zeroized on drop and redacted from `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedSiteState {
    pub browser_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    pub profile_id: String,
    pub url: String,
    #[serde(default)]
    pub cookies: Vec<PersistedCookie>,
    #[serde(default)]
    pub local_storage: Vec<OriginLocalStorage>,
}

impl Drop for ExportedSiteState {
    fn drop(&mut self) {
        self.url.zeroize();
        for cookie in &mut self.cookies {
            zeroize_cookie(cookie);
        }
        self.cookies.clear();
        self.local_storage.clear();
    }
}

impl fmt::Debug for ExportedSiteState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportedSiteState")
            .field("browser_id", &self.browser_id)
            .field("profile_id", &self.profile_id)
            .field("cookie_count", &self.cookies.len())
            .field("local_storage_origins", &self.local_storage.len())
            .finish_non_exhaustive()
    }
}

/// Filters exported cookies and `localStorage` strictly to the chosen tab's single registrable
/// domain. Refuses private profiles and non-registrable URLs.
pub fn filter_exported_state_for_domain(
    tab_url: &str,
    profile_id: &str,
    tab_id: Option<String>,
    cookies: Vec<PersistedCookie>,
    local_storage: Vec<OriginLocalStorage>,
) -> Result<LoginHandoffPayload, LoginHandoffError> {
    if is_private_profile_id(profile_id) {
        return Err(LoginHandoffError::PrivateRefused);
    }
    let trimmed_profile = profile_id.trim();
    if trimmed_profile.is_empty() {
        return Err(LoginHandoffError::InvalidRequest(
            "profileId cannot be empty".into(),
        ));
    }
    let reg_domain = extract_registrable_domain_from_url(tab_url)?;
    let fallback_host = derive_cookie_host_from_url(tab_url).ok();

    let filtered_cookies: Vec<PersistedCookie> = cookies
        .into_iter()
        .filter(|cookie| {
            let effective_host = cookie
                .domain
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .or(fallback_host.as_deref());
            effective_host.is_some_and(|host| host_matches_registrable_domain(host, &reg_domain))
        })
        .collect();

    let filtered_storage: Vec<OriginLocalStorage> = local_storage
        .into_iter()
        .filter(|storage| {
            extract_registrable_domain_from_url(&storage.origin)
                .is_ok_and(|origin_reg| origin_reg == reg_domain)
        })
        .collect();

    Ok(LoginHandoffPayload {
        registrable_domain: reg_domain,
        profile_id: trimmed_profile.to_owned(),
        tab_url: tab_url.trim().to_owned(),
        tab_id,
        cookies: filtered_cookies,
        local_storage: filtered_storage,
    })
}

/// Strictly validates a decrypted [`LoginHandoffPayload`] on the target machine so a buggy or
/// compromised sender can NEVER smuggle cookies or `localStorage` for a second domain or a
/// private profile.
pub fn validate_decrypted_payload(
    expected_domain: &str,
    expected_profile_id: &str,
    payload: &LoginHandoffPayload,
) -> Result<(), LoginHandoffError> {
    if is_private_profile_id(expected_profile_id) || is_private_profile_id(&payload.profile_id) {
        return Err(LoginHandoffError::PrivateRefused);
    }
    if payload.profile_id.trim().is_empty() || payload.profile_id != expected_profile_id {
        return Err(LoginHandoffError::DomainMismatch);
    }
    let canonical_reg =
        extract_registrable_domain(expected_domain).ok_or(LoginHandoffError::InvalidDomain)?;
    if payload.registrable_domain != canonical_reg {
        return Err(LoginHandoffError::DomainMismatch);
    }
    let url_reg = extract_registrable_domain_from_url(&payload.tab_url)
        .map_err(|_| LoginHandoffError::DomainMismatch)?;
    if url_reg != canonical_reg {
        return Err(LoginHandoffError::DomainMismatch);
    }
    let fallback_host = derive_cookie_host_from_url(&payload.tab_url).ok();
    for cookie in &payload.cookies {
        let effective_host = cookie
            .domain
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .or(fallback_host.as_deref())
            .ok_or(LoginHandoffError::DomainMismatch)?;
        if !host_matches_registrable_domain(effective_host, &canonical_reg) {
            return Err(LoginHandoffError::DomainMismatch);
        }
    }
    for storage in &payload.local_storage {
        let origin_reg = extract_registrable_domain_from_url(&storage.origin)
            .map_err(|_| LoginHandoffError::DomainMismatch)?;
        if origin_reg != canonical_reg {
            return Err(LoginHandoffError::DomainMismatch);
        }
    }
    Ok(())
}

/// Sealed, signed, single-use, 60-second bundle sent directly between two paired machines
/// (`POST /api/v1/browser/login-handoff`). Never written to disk or sent to the account service.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginHandoffBundle {
    pub version: u8,
    pub signer_device_id: String,
    pub target_device_id: String,
    pub registrable_domain: String,
    pub profile_id: String,
    pub issued_at: i64,
    pub expires_at: i64,
    pub nonce_b64: String,
    pub sealed_b64: String,
    pub signature_b64: String,
}

impl fmt::Debug for LoginHandoffBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginHandoffBundle")
            .field("version", &self.version)
            .field("signer_device_id", &self.signer_device_id)
            .field("target_device_id", &self.target_device_id)
            .field("profile_id", &self.profile_id)
            .field("issued_at", &self.issued_at)
            .field("expires_at", &self.expires_at)
            .field("sealed_b64_len", &self.sealed_b64.len())
            .finish_non_exhaustive()
    }
}

fn frame_plaintext(
    target_device_id: &str,
    nonce: &[u8; 32],
    payload: &LoginHandoffPayload,
) -> Result<Zeroizing<Vec<u8>>, LoginHandoffError> {
    let json_bytes = Zeroizing::new(
        serde_json::to_vec(payload)
            .map_err(|e| LoginHandoffError::InvalidRequest(e.to_string()))?,
    );
    let mut framed = Zeroizing::new(Vec::with_capacity(
        LOGIN_HANDOFF_DOMAIN.len() + target_device_id.len() + 1 + 32 + json_bytes.len(),
    ));
    framed.extend_from_slice(LOGIN_HANDOFF_DOMAIN);
    framed.extend_from_slice(target_device_id.as_bytes());
    framed.push(0);
    framed.extend_from_slice(nonce);
    framed.extend_from_slice(&json_bytes);
    Ok(framed)
}

#[allow(clippy::too_many_arguments)]
fn signature_preimage(
    version: u8,
    signer_device_id: &str,
    target_device_id: &str,
    registrable_domain: &str,
    profile_id: &str,
    issued_at: i64,
    expires_at: i64,
    nonce: &[u8; 32],
    sealed: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(LOGIN_HANDOFF_DOMAIN);
    out.extend_from_slice(b"signature\0");
    out.push(version);
    for part in [
        signer_device_id,
        target_device_id,
        registrable_domain,
        profile_id,
    ] {
        out.extend_from_slice(&(part.len() as u32).to_be_bytes());
        out.extend_from_slice(part.as_bytes());
    }
    out.extend_from_slice(&issued_at.to_be_bytes());
    out.extend_from_slice(&expires_at.to_be_bytes());
    out.extend_from_slice(nonce);
    out.extend_from_slice(&Sha256::digest(sealed));
    out
}

/// In-memory single-use nonce replay guard. Never touches disk.
#[derive(Debug, Default)]
pub struct ReplayCache {
    seen: Mutex<HashMap<[u8; 32], i64>>,
}

impl ReplayCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Read-only check whether `nonce` has already been consumed.
    #[must_use]
    pub fn contains(&self, nonce: &[u8; 32]) -> bool {
        self.seen.lock().contains_key(nonce)
    }

    /// Atomically records `nonce` with `expires_at`, pruning expired entries past grace.
    /// Returns `Err(LoginHandoffError::Replayed)` if already consumed.
    pub fn claim(
        &self,
        nonce: [u8; 32],
        expires_at: i64,
        now_secs: i64,
    ) -> Result<(), LoginHandoffError> {
        let mut guard = self.seen.lock();
        let cutoff = now_secs.saturating_sub(LOGIN_HANDOFF_TTL_SECS * 2);
        if guard.len() > 1024 {
            guard.retain(|_, exp| *exp >= cutoff);
        }
        if guard.contains_key(&nonce) {
            return Err(LoginHandoffError::Replayed);
        }
        guard.insert(nonce, expires_at);
        Ok(())
    }
}

/// Seals and signs a single-site [`LoginHandoffPayload`] for `target` with a 60-second lifetime.
pub fn seal_login_handoff_bundle(
    sender: &Identity,
    target: &Device,
    payload: &LoginHandoffPayload,
    now_secs: i64,
) -> Result<LoginHandoffBundle, LoginHandoffError> {
    if target.revoked_at.is_some() {
        return Err(LoginHandoffError::UntrustedSigner);
    }
    let signer_device_id = sender.device_id().to_string();
    let target_device_id = target.device_id.to_string();
    if signer_device_id == target_device_id {
        return Err(LoginHandoffError::SelfSigned);
    }
    validate_decrypted_payload(&payload.registrable_domain, &payload.profile_id, payload)?;

    let mut nonce = [0_u8; 32];
    OsRng.fill_bytes(&mut nonce);
    let issued_at = now_secs;
    let expires_at = now_secs.saturating_add(LOGIN_HANDOFF_TTL_SECS);
    let framed = frame_plaintext(&target_device_id, &nonce, payload)?;
    let sealed = age_encrypt(&framed, std::slice::from_ref(&target.x25519_recipient))
        .map_err(|_| LoginHandoffError::InvalidRequest("failed to seal login handoff".into()))?;
    let preimage = signature_preimage(
        LOGIN_HANDOFF_BUNDLE_VERSION,
        &signer_device_id,
        &target_device_id,
        &payload.registrable_domain,
        &payload.profile_id,
        issued_at,
        expires_at,
        &nonce,
        &sealed,
    );
    let signature = sender.sign(&preimage);
    Ok(LoginHandoffBundle {
        version: LOGIN_HANDOFF_BUNDLE_VERSION,
        signer_device_id,
        target_device_id,
        registrable_domain: payload.registrable_domain.clone(),
        profile_id: payload.profile_id.clone(),
        issued_at,
        expires_at,
        nonce_b64: BASE64.encode(nonce),
        sealed_b64: BASE64.encode(&sealed),
        signature_b64: BASE64.encode(signature.to_bytes()),
    })
}

/// Verifies every security invariant on `bundle`, marks its nonce consumed in `replay_cache`,
/// decrypts the payload in memory, and strictly re-verifies every cookie and `localStorage`
/// origin belongs to `bundle.registrable_domain`.
pub fn open_login_handoff_bundle(
    target_identity: &Identity,
    signer_ed25519_pub: Option<[u8; 32]>,
    replay_cache: &ReplayCache,
    bundle: &LoginHandoffBundle,
    now_secs: i64,
) -> Result<LoginHandoffPayload, LoginHandoffError> {
    if bundle.version != LOGIN_HANDOFF_BUNDLE_VERSION {
        return Err(LoginHandoffError::InvalidRequest(
            "unsupported login handoff bundle version".into(),
        ));
    }
    if is_private_profile_id(&bundle.profile_id) {
        return Err(LoginHandoffError::PrivateRefused);
    }
    let me = target_identity.device_id().to_string();
    if bundle.target_device_id != me {
        return Err(LoginHandoffError::WrongTarget);
    }
    if bundle.signer_device_id == me {
        return Err(LoginHandoffError::SelfSigned);
    }
    if bundle.expires_at <= bundle.issued_at
        || bundle.expires_at.saturating_sub(bundle.issued_at) > LOGIN_HANDOFF_TTL_SECS
    {
        return Err(LoginHandoffError::Expired);
    }
    if now_secs >= bundle.expires_at
        || bundle.issued_at > now_secs.saturating_add(MAX_CLOCK_SKEW_SECS)
    {
        return Err(LoginHandoffError::Expired);
    }
    let canonical_reg = extract_registrable_domain(&bundle.registrable_domain)
        .ok_or(LoginHandoffError::InvalidDomain)?;
    if canonical_reg != bundle.registrable_domain {
        return Err(LoginHandoffError::InvalidDomain);
    }

    let nonce_raw = BASE64
        .decode(bundle.nonce_b64.as_bytes())
        .map_err(|_| LoginHandoffError::InvalidRequest("invalid nonceB64".into()))?;
    let nonce = <[u8; 32]>::try_from(nonce_raw.as_slice())
        .map_err(|_| LoginHandoffError::InvalidRequest("nonceB64 must be 32 bytes".into()))?;
    if replay_cache.contains(&nonce) {
        return Err(LoginHandoffError::Replayed);
    }

    let sealed = BASE64
        .decode(bundle.sealed_b64.as_bytes())
        .map_err(|_| LoginHandoffError::InvalidRequest("invalid sealedB64".into()))?;
    let sig_raw = BASE64
        .decode(bundle.signature_b64.as_bytes())
        .map_err(|_| LoginHandoffError::BadSignature)?;
    let signature = Signature::from_slice(&sig_raw).map_err(|_| LoginHandoffError::BadSignature)?;

    let signer_pub = signer_ed25519_pub.ok_or(LoginHandoffError::UntrustedSigner)?;
    let verifying_key =
        VerifyingKey::from_bytes(&signer_pub).map_err(|_| LoginHandoffError::UntrustedSigner)?;
    let preimage = signature_preimage(
        bundle.version,
        &bundle.signer_device_id,
        &me,
        &bundle.registrable_domain,
        &bundle.profile_id,
        bundle.issued_at,
        bundle.expires_at,
        &nonce,
        &sealed,
    );
    verifying_key
        .verify_strict(&preimage, &signature)
        .map_err(|_| LoginHandoffError::BadSignature)?;

    // Claim nonce ONLY after cryptographic verification succeeds so unauthenticated traffic
    // cannot bloat the replay map, while still blocking concurrent replays atomically.
    replay_cache.claim(nonce, bundle.expires_at, now_secs)?;

    let decrypted =
        age_decrypt(&sealed, target_identity).map_err(|_| LoginHandoffError::DecryptFailed)?;
    let mut expected_prefix = Vec::with_capacity(LOGIN_HANDOFF_DOMAIN.len() + me.len() + 1 + 32);
    expected_prefix.extend_from_slice(LOGIN_HANDOFF_DOMAIN);
    expected_prefix.extend_from_slice(me.as_bytes());
    expected_prefix.push(0);
    expected_prefix.extend_from_slice(&nonce);
    if decrypted.len() < expected_prefix.len()
        || !ct_eq_bytes(&decrypted[..expected_prefix.len()], &expected_prefix)
    {
        return Err(LoginHandoffError::DecryptFailed);
    }

    let payload: LoginHandoffPayload = serde_json::from_slice(&decrypted[expected_prefix.len()..])
        .map_err(|_| LoginHandoffError::DecryptFailed)?;
    validate_decrypted_payload(&bundle.registrable_domain, &bundle.profile_id, &payload)?;
    Ok(payload)
}

/// Outcome reported after importing a handed-off site login on the target machine and reloading.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LoginHandoffOutcome {
    Works,
    Refused,
    Unknown,
}

/// Post-reload signals gathered on the target machine to classify sign-in reuse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReloadInspection {
    pub initial_url: String,
    pub final_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(default)]
    pub has_password_field_after_reload: bool,
}

/// Deterministic URL auth-page heuristic used by [`classify_reload_outcome`].
fn is_auth_like_url(raw_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw_url.trim()) else {
        return false;
    };
    if let Some(host) = parsed.host_str() {
        let lower_host = host.to_ascii_lowercase();
        for prefix in ["login.", "signin.", "auth.", "sso.", "accounts.", "idp."] {
            if lower_host.starts_with(prefix) {
                return true;
            }
        }
    }
    let path = parsed.path().to_ascii_lowercase();
    if path.contains("/session/new")
        || path.contains("/sessions/new")
        || path.contains("/users/sign_in")
        || path.contains("/account/login")
        || path.contains("/accounts/login")
    {
        return true;
    }
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        if matches!(
            segment,
            "login"
                | "signin"
                | "sign-in"
                | "sign_in"
                | "log-in"
                | "log_in"
                | "auth"
                | "oauth"
                | "oauth2"
                | "sso"
                | "saml"
                | "authenticate"
                | "authorize"
        ) {
            return true;
        }
    }
    false
}

/// Classifies the target page's post-reload sign-in state deterministically:
/// 1. HTTP `401` or `403` -> [`LoginHandoffOutcome::Refused`].
/// 2. Redirected from a non-auth URL to a login/signin/auth/SSO URL, OR newly displays a
///    password input when the initial URL was not an auth page -> [`LoginHandoffOutcome::Refused`].
/// 3. HTTP `2xx` staying on the same registrable domain and a non-auth URL with no password
///    prompt -> [`LoginHandoffOutcome::Works`].
/// 4. Any ambiguous signal (missing status code, server error, external non-auth redirect, or
///    starting on a login page) -> [`LoginHandoffOutcome::Unknown`].
#[must_use]
pub fn classify_reload_outcome(inspection: &ReloadInspection) -> LoginHandoffOutcome {
    if matches!(inspection.status_code, Some(401 | 403)) {
        return LoginHandoffOutcome::Refused;
    }
    let initial_is_auth = is_auth_like_url(&inspection.initial_url);
    let final_is_auth = is_auth_like_url(&inspection.final_url);
    if !initial_is_auth && (final_is_auth || inspection.has_password_field_after_reload) {
        return LoginHandoffOutcome::Refused;
    }
    let initial_reg = extract_registrable_domain_from_url(&inspection.initial_url).ok();
    let final_reg = extract_registrable_domain_from_url(&inspection.final_url).ok();
    if matches!(inspection.status_code, Some(200..=299))
        && initial_reg.is_some()
        && initial_reg == final_reg
        && !final_is_auth
        && !inspection.has_password_field_after_reload
    {
        return LoginHandoffOutcome::Works;
    }
    LoginHandoffOutcome::Unknown
}

/// Wire & UI result returned after sending/importing a single-site login handoff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginHandoffResult {
    pub outcome: LoginHandoffOutcome,
    pub registrable_domain: String,
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_id: Option<String>,
    pub message: String,
    pub offer_live_view: bool,
    pub offer_vault_sign_in: bool,
}

impl LoginHandoffResult {
    #[must_use]
    pub fn from_outcome(
        outcome: LoginHandoffOutcome,
        registrable_domain: String,
        profile_id: String,
        tab_id: Option<String>,
        browser_id: Option<String>,
    ) -> Self {
        let (message, offer_live_view, offer_vault_sign_in) = match outcome {
            LoginHandoffOutcome::Works => (
                "Login transferred and active on target".to_owned(),
                false,
                false,
            ),
            LoginHandoffOutcome::Refused => (
                "Target could not reuse this login (device-bound or rejected session)".to_owned(),
                true,
                true,
            ),
            LoginHandoffOutcome::Unknown => (
                "Login transferred; target sign-in status could not be confirmed".to_owned(),
                false,
                false,
            ),
        };
        Self {
            outcome,
            registrable_domain,
            profile_id,
            tab_id,
            browser_id,
            message,
            offer_live_view,
            offer_vault_sign_in,
        }
    }
}

/// Target browser import + reload outcome returned by [`LoginHandoffBrowserAdapter::import_and_reload`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedReloadSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    pub inspection: ReloadInspection,
}

/// Memory-only browser state export (sender) and import + reload (target) abstraction.
pub trait LoginHandoffBrowserAdapter: Send + Sync + 'static {
    fn export_tab_state<'a>(
        &'a self,
        browser_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ExportedSiteState, LoginHandoffError>> + Send + 'a>>;

    fn import_and_reload<'a>(
        &'a self,
        payload: LoginHandoffPayload,
    ) -> Pin<Box<dyn Future<Output = Result<ImportedReloadSummary, LoginHandoffError>> + Send + 'a>>;
}

/// Optional transport seam allowing tests to deliver a sealed [`LoginHandoffBundle`] directly
/// to an in-process target without standing up full paired-host inventory files.
pub trait LoginHandoffTransport: Send + Sync + 'static {
    fn resolve_target_device<'a>(
        &'a self,
        target_host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(String, Device), LoginHandoffError>> + Send + 'a>>;

    fn post_bundle<'a>(
        &'a self,
        target_host: &'a str,
        bundle: &'a LoginHandoffBundle,
    ) -> Pin<Box<dyn Future<Output = Result<LoginHandoffResult, LoginHandoffError>> + Send + 'a>>;
}

/// Daemon-owned coordinator serving both sending (`send_login`) and receiving (`receive_bundle`)
/// of single-site login handoffs. Keeps replay nonces strictly in memory.
pub struct LoginHandoffService {
    vault: RwLock<Option<Arc<VaultBrokerSlot>>>,
    paired_hosts: RwLock<Option<PairedHostService>>,
    headless_browser: RwLock<Option<Arc<HeadlessBrowserBackend>>>,
    browser_adapter: RwLock<Option<Arc<dyn LoginHandoffBrowserAdapter>>>,
    device_verifier: RwLock<Option<Arc<dyn VaultDeviceVerifier>>>,
    custom_transport: RwLock<Option<Arc<dyn LoginHandoffTransport>>>,
    replay_cache: ReplayCache,
    now_fn: RwLock<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

impl Default for LoginHandoffService {
    fn default() -> Self {
        Self::new()
    }
}

impl LoginHandoffService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            vault: RwLock::new(None),
            paired_hosts: RwLock::new(None),
            headless_browser: RwLock::new(None),
            browser_adapter: RwLock::new(None),
            device_verifier: RwLock::new(None),
            custom_transport: RwLock::new(None),
            replay_cache: ReplayCache::new(),
            now_fn: RwLock::new(Arc::new(system_now_secs)),
        }
    }

    pub fn set_vault_broker(&self, vault: Arc<VaultBrokerSlot>) {
        *self.vault.write() = Some(vault);
    }

    pub fn set_paired_hosts(&self, hosts: PairedHostService) {
        *self.paired_hosts.write() = Some(hosts);
    }

    pub fn set_headless_browser(&self, headless: Arc<HeadlessBrowserBackend>) {
        *self.headless_browser.write() = Some(headless);
    }

    pub fn set_browser_adapter(&self, adapter: Arc<dyn LoginHandoffBrowserAdapter>) {
        *self.browser_adapter.write() = Some(adapter);
    }

    pub fn set_device_verifier(&self, verifier: Arc<dyn VaultDeviceVerifier>) {
        *self.device_verifier.write() = Some(verifier);
    }

    pub fn set_transport(&self, transport: Arc<dyn LoginHandoffTransport>) {
        *self.custom_transport.write() = Some(transport);
    }

    /// Injects a deterministic clock (unix seconds) for expiry tests without sleeps.
    pub fn set_clock(&self, now_fn: Arc<dyn Fn() -> i64 + Send + Sync>) {
        *self.now_fn.write() = now_fn;
    }

    fn now_secs(&self) -> i64 {
        let clock = self.now_fn.read().clone();
        clock()
    }

    fn effective_adapter(&self) -> Arc<dyn LoginHandoffBrowserAdapter> {
        if let Some(adapter) = self.browser_adapter.read().clone() {
            return adapter;
        }
        Arc::new(DaemonLoginHandoffBrowserAdapter {
            headless: self.headless_browser.read().clone(),
        })
    }

    async fn lookup_active_signer_key(
        &self,
        signer_device_id: &str,
    ) -> Result<Option<[u8; 32]>, LoginHandoffError> {
        if let Some(verifier) = self.device_verifier.read().clone() {
            return verifier
                .active_device_ed25519_pub(signer_device_id)
                .map_err(|_| LoginHandoffError::BrokerUnavailable);
        }
        let Some(slot) = self.vault.read().clone() else {
            return Err(LoginHandoffError::BrokerUnavailable);
        };
        let Some(broker) = slot.broker().await else {
            return Err(LoginHandoffError::BrokerUnavailable);
        };
        let parsed = match signer_device_id.parse::<DeviceId>() {
            Ok(id) => id,
            Err(_) => return Ok(None),
        };
        ferryx_foundation::task::spawn_blocking(move || {
            let store = broker
                .store_for_test()
                .map_err(|_| LoginHandoffError::BrokerUnavailable)?;
            let device = store
                .get_device(parsed)
                .map_err(|_| LoginHandoffError::BrokerUnavailable)?;
            Ok(device
                .filter(|dev| dev.revoked_at.is_none())
                .map(|dev| dev.ed25519_pub))
        })
        .await
        .map_err(|_| LoginHandoffError::BrokerUnavailable)?
    }

    async fn lookup_enrolled_target_device(
        &self,
        vault: &VaultBrokerSlot,
        device_id: &str,
    ) -> Result<Device, LoginHandoffError> {
        let Some(broker) = vault.broker().await else {
            return Err(LoginHandoffError::BrokerUnavailable);
        };
        let parsed = device_id
            .parse::<DeviceId>()
            .map_err(|_| LoginHandoffError::UntrustedSigner)?;
        let found = ferryx_foundation::task::spawn_blocking(move || {
            let store = broker
                .store_for_test()
                .map_err(|_| LoginHandoffError::BrokerUnavailable)?;
            store
                .get_device(parsed)
                .map_err(|_| LoginHandoffError::BrokerUnavailable)
        })
        .await
        .map_err(|_| LoginHandoffError::BrokerUnavailable)??;
        let device = found.ok_or(LoginHandoffError::UntrustedSigner)?;
        if device.revoked_at.is_some() {
            return Err(LoginHandoffError::UntrustedSigner);
        }
        Ok(device)
    }

    /// Sender-side flow:
    /// 1. Resolve target paired host & enrolled vault device X25519 recipient.
    /// 2. Require local OS presence (`vault.presence().confirm(...)`) BEFORE exporting.
    /// 3. Export cookies + `localStorage` in memory, refusing private profiles and filtering
    ///    strictly to the tab's single registrable domain.
    /// 4. Seal to target's vault X25519 key and Ed25519-sign with sender's vault identity (60s TTL).
    /// 5. POST directly to target's `/api/v1/browser/login-handoff` over paired-host channel.
    pub async fn send_login(
        &self,
        browser_id: &str,
        target_host: &str,
    ) -> Result<LoginHandoffResult, LoginHandoffError> {
        let browser_id = browser_id.trim();
        let target_host = target_host.trim();
        if browser_id.is_empty() {
            return Err(LoginHandoffError::InvalidRequest(
                "browserId is required".into(),
            ));
        }
        if target_host.is_empty() {
            return Err(LoginHandoffError::InvalidRequest(
                "targetHost is required".into(),
            ));
        }

        let vault = self
            .vault
            .read()
            .clone()
            .ok_or(LoginHandoffError::BrokerUnavailable)?;
        let sender_identity = vault
            .load_identity_async()
            .await
            .map_err(|_| LoginHandoffError::BrokerUnavailable)?;

        // 1. Resolve target paired host + enrolled target vault device BEFORE prompting user.
        let custom_transport = self.custom_transport.read().clone();
        let (target_label, resolved_host_id, target_device) =
            if let Some(transport) = custom_transport.as_ref() {
                let (label, device) = transport.resolve_target_device(target_host).await?;
                (label, target_host.to_owned(), device)
            } else {
                let service = self.paired_hosts.read().clone().ok_or_else(|| {
                    LoginHandoffError::Transport("paired hosts unavailable".into())
                })?;
                let known = service
                    .list()
                    .await
                    .map_err(|e| LoginHandoffError::Transport(e.code))?;
                let host = ferryx_paired_host_runtime::host_ref::resolve_host(&known, target_host)
                    .map_err(|miss| LoginHandoffError::NotFound(miss.message))?;
                if host.grant_scope != GrantScope::Machine {
                    return Err(LoginHandoffError::ForbiddenTransport);
                }
                if !host.online || host.unavailable_reason.is_some() {
                    return Err(LoginHandoffError::Transport(format!(
                        "target host '{}' is offline",
                        host.display_label
                    )));
                }

                // Confirm target advertises `browserLoginHandoffV1`.
                let caps_reply = paired_host_client::host_secure_request(
                    &service,
                    &host.host_id,
                    "GET",
                    "/api/v1/capabilities",
                    None,
                    64 * 1024,
                )
                .await
                .map_err(|e| LoginHandoffError::Transport(e.code))?;
                if !(200..300).contains(&caps_reply.status) {
                    return Err(LoginHandoffError::Transport(format!(
                        "capabilities HTTP {}",
                        caps_reply.status
                    )));
                }
                let caps_doc: serde_json::Value = serde_json::from_slice(&caps_reply.body)
                    .map_err(|_| LoginHandoffError::TargetUnsupported)?;
                let supports_handoff = caps_doc
                    .get("capabilities")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|list| {
                        list.iter()
                            .any(|cap| cap.as_str() == Some(BROWSER_LOGIN_HANDOFF_CAPABILITY))
                    });
                if !supports_handoff {
                    return Err(LoginHandoffError::TargetUnsupported);
                }

                // Resolve target host's vault device id from paired-sync link or live introduction,
                // then look up the trusted enrolled X25519 recipient in our own local vault store.
                let slot_vault_home = vault.home().unwrap_or_else(vault_home);
                let linked_device_id =
                    ferryx_vault::auto_sync::host_vault_device_id(&slot_vault_home, &host.host_id)
                        .await;
                let (target_device_id, unverified_intro) = match linked_device_id {
                    Some(id) => (id, None),
                    None => {
                        let intro_reply = paired_host_client::host_secure_request(
                            &service,
                            &host.host_id,
                            "GET",
                            "/api/v1/vault/devices/introduction",
                            None,
                            64 * 1024,
                        )
                        .await
                        .map_err(|e| LoginHandoffError::Transport(e.code))?;
                        if !(200..300).contains(&intro_reply.status) {
                            return Err(LoginHandoffError::UntrustedSigner);
                        }
                        let intro: VaultDeviceIntroV1 =
                            serde_json::from_slice(&intro_reply.body)
                                .map_err(|_| LoginHandoffError::UntrustedSigner)?;
                        (intro.sender_device_id.clone(), Some(intro))
                    }
                };
                let device = self
                    .lookup_enrolled_target_device(&vault, &target_device_id)
                    .await?;
                if let Some(intro) = unverified_intro {
                    intro
                        .verify(&device.ed25519_pub)
                        .map_err(|_| LoginHandoffError::UntrustedSigner)?;
                }
                (host.display_label, host.host_id, device)
            };

        if target_device.device_id == sender_identity.device_id() {
            return Err(LoginHandoffError::SelfSigned);
        }

        // 2. Require LOCAL OS presence on the sending machine EVERY time BEFORE exporting.
        let presence = vault.presence();
        let prompt_reason = format!("send one site login to {target_label}");
        let presence_result = ferryx_foundation::task::spawn_blocking(move || {
            presence.confirm(&prompt_reason, DEFAULT_PRESENCE_TIMEOUT)
        })
        .await
        .map_err(|_| LoginHandoffError::PresenceDenied("presence worker failed".into()))?;
        if let Err(err) = presence_result {
            return Err(map_presence_error(err));
        }

        // 3. Export single-site state strictly in memory, refusing private profiles and isolating
        //    only the chosen tab's registrable domain.
        let adapter = self.effective_adapter();
        let exported = adapter.export_tab_state(browser_id).await?;
        let payload = filter_exported_state_for_domain(
            &exported.url,
            &exported.profile_id,
            exported.tab_id.clone(),
            exported.cookies.clone(),
            exported.local_storage.clone(),
        )?;
        drop(exported);

        // 4. Seal to target's vault X25519 key and Ed25519-sign with sender's vault identity.
        let now = self.now_secs();
        let bundle = seal_login_handoff_bundle(&sender_identity, &target_device, &payload, now)?;
        drop(payload);

        // 5. Transmit directly to target (single-use, no retry, never account service).
        if let Some(transport) = custom_transport {
            return transport.post_bundle(&resolved_host_id, &bundle).await;
        }
        let service = self
            .paired_hosts
            .read()
            .clone()
            .ok_or_else(|| LoginHandoffError::Transport("paired hosts unavailable".into()))?;
        let body = Zeroizing::new(
            serde_json::to_vec(&bundle)
                .map_err(|e| LoginHandoffError::InvalidRequest(e.to_string()))?,
        );
        let reply = paired_host_client::host_secure_request_with(
            &service,
            &resolved_host_id,
            "POST",
            LOGIN_HANDOFF_ROUTE,
            Some(&body),
            LOGIN_HANDOFF_MAX_BODY_BYTES,
            RequestOptions {
                retry: false,
                timeout: LOGIN_HANDOFF_REQUEST_TIMEOUT,
            },
        )
        .await
        .map_err(|e| LoginHandoffError::Transport(e.code))?;

        if (200..300).contains(&reply.status) {
            return serde_json::from_slice::<LoginHandoffResult>(&reply.body)
                .map_err(|e| LoginHandoffError::InvalidRequest(e.to_string()));
        }
        let remote_code = serde_json::from_slice::<serde_json::Value>(&reply.body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| format!("HTTP_{}", reply.status));
        Err(error_from_remote_code(&remote_code))
    }

    /// Target-side reception: verifies signer/expiry/nonce/signature/recipient, decrypts in
    /// memory, verifies single-domain isolation & non-private profile, imports directly into the
    /// matching `profileId`, reloads, and returns the classified [`LoginHandoffResult`].
    pub async fn receive_bundle(
        &self,
        bundle: LoginHandoffBundle,
    ) -> Result<LoginHandoffResult, LoginHandoffError> {
        let vault = self
            .vault
            .read()
            .clone()
            .ok_or(LoginHandoffError::BrokerUnavailable)?;
        let target_identity = vault
            .load_identity_async()
            .await
            .map_err(|_| LoginHandoffError::BrokerUnavailable)?;
        let signer_pub = self
            .lookup_active_signer_key(&bundle.signer_device_id)
            .await?;
        let now = self.now_secs();
        let payload = open_login_handoff_bundle(
            &target_identity,
            signer_pub,
            &self.replay_cache,
            &bundle,
            now,
        )?;
        let reg_domain = payload.registrable_domain.clone();
        let profile_id = payload.profile_id.clone();
        let payload_tab_id = payload.tab_id.clone();

        let adapter = self.effective_adapter();
        let summary = adapter.import_and_reload(payload).await?;
        let outcome = classify_reload_outcome(&summary.inspection);
        Ok(LoginHandoffResult::from_outcome(
            outcome,
            reg_domain,
            profile_id,
            summary.tab_id.or(payload_tab_id),
            summary.browser_id,
        ))
    }
}

/// Production daemon adapter routing in-memory export & import/reload to either the verified
/// desktop GUI process (`send_verified_browser_cli_request_at_path`) or the daemon's own
/// [`HeadlessBrowserBackend`]. Never writes any temporary file or bundle to disk.
pub struct DaemonLoginHandoffBrowserAdapter {
    headless: Option<Arc<HeadlessBrowserBackend>>,
}

impl DaemonLoginHandoffBrowserAdapter {
    async fn export_via_gui(
        &self,
        browser_id: &str,
    ) -> Result<ExportedSiteState, LoginHandoffError> {
        let socket_path = crate::browser_cli::browser_cli_socket_path();
        let request = crate::browser_cli::BrowserCliRequest::LoginHandoffExport {
            browser_id: browser_id.to_owned(),
        };
        let reply = tokio::time::timeout(
            LOCAL_GUI_BRIDGE_TIMEOUT,
            crate::browser_cli::send_verified_browser_cli_request_at_path(request, &socket_path),
        )
        .await
        .map_err(|_| LoginHandoffError::BrowserUnavailable("desktop browser timed out".into()))?
        .map_err(|e| LoginHandoffError::BrowserUnavailable(e.to_string()))?;
        match reply {
            crate::browser_cli::BrowserCliResponse::LoginHandoffExported { state } => Ok(state),
            crate::browser_cli::BrowserCliResponse::Error { code, message, .. } => {
                Err(map_browser_cli_error(&code, message))
            }
            _ => Err(LoginHandoffError::BrowserUnavailable(
                "unexpected desktop browser export response".into(),
            )),
        }
    }

    async fn import_via_gui(
        &self,
        payload: LoginHandoffPayload,
    ) -> Result<ImportedReloadSummary, LoginHandoffError> {
        let socket_path = crate::browser_cli::browser_cli_socket_path();
        let request = crate::browser_cli::BrowserCliRequest::LoginHandoffImport { payload };
        let reply = tokio::time::timeout(
            LOCAL_GUI_BRIDGE_TIMEOUT,
            crate::browser_cli::send_verified_browser_cli_request_at_path(request, &socket_path),
        )
        .await
        .map_err(|_| LoginHandoffError::BrowserUnavailable("desktop browser timed out".into()))?
        .map_err(|e| LoginHandoffError::BrowserUnavailable(e.to_string()))?;
        match reply {
            crate::browser_cli::BrowserCliResponse::LoginHandoffImported { summary } => Ok(summary),
            crate::browser_cli::BrowserCliResponse::Error { code, message, .. } => {
                Err(map_browser_cli_error(&code, message))
            }
            _ => Err(LoginHandoffError::BrowserUnavailable(
                "unexpected desktop browser import response".into(),
            )),
        }
    }

    #[cfg(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
    async fn export_via_headless(
        &self,
        headless: &Arc<HeadlessBrowserBackend>,
        browser_id: &str,
    ) -> Result<ExportedSiteState, LoginHandoffError> {
        use crate::browser::agent::cef_backend;
        use crate::browser::cef_engine;

        let state = headless
            .manager()
            .get_state(browser_id)
            .map_err(|_| LoginHandoffError::NotFound(browser_id.to_owned()))?;
        if state.profile_id.is_private() {
            return Err(LoginHandoffError::PrivateRefused);
        }
        let tab = state.webview_label.clone();
        let cookies = if cef_engine::is_cef_tab(&tab) {
            cef_backend::cookies(&tab, &[])
                .await
                .map_err(|e| LoginHandoffError::BrowserUnavailable(e.to_string()))?
                .into_iter()
                .map(|c| PersistedCookie::from_cookie(&c))
                .collect()
        } else {
            Vec::new()
        };
        let raw_storage = if cef_engine::is_cef_tab(&tab) {
            cef_backend::eval(&tab, LOCAL_STORAGE_ONLY_DUMP_SCRIPT)
                .await
                .ok()
        } else {
            headless
                .engine()
                .evaluate(&tab, LOCAL_STORAGE_ONLY_DUMP_SCRIPT)
                .await
                .ok()
        };
        let local_storage = raw_storage
            .as_deref()
            .and_then(|raw| parse_origin_local_storage_dump(raw, &state.url))
            .into_iter()
            .collect();
        Ok(ExportedSiteState {
            browser_id: state.browser_id,
            tab_id: None,
            profile_id: state.profile_id.as_str().to_owned(),
            url: state.url,
            cookies,
            local_storage,
        })
    }

    #[cfg(not(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    )))]
    async fn export_via_headless(
        &self,
        _headless: &Arc<HeadlessBrowserBackend>,
        _browser_id: &str,
    ) -> Result<ExportedSiteState, LoginHandoffError> {
        Err(LoginHandoffError::BrowserUnavailable(
            "headless Chromium engine is not compiled in this build".into(),
        ))
    }

    #[cfg(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
    async fn import_via_headless(
        &self,
        headless: &Arc<HeadlessBrowserBackend>,
        payload: LoginHandoffPayload,
    ) -> Result<ImportedReloadSummary, LoginHandoffError> {
        use crate::browser::agent::{cdp_automation, cef_backend};
        use crate::browser::cef_engine;
        use crate::browser::security::BrowserSecurityContext;
        use crate::remote::headless_browser_backend::{OpenHeadlessTabRequest, DEFAULT_VIEWPORT};

        if is_private_profile_id(&payload.profile_id) {
            return Err(LoginHandoffError::PrivateRefused);
        }

        // Reuse an existing headless tab in the exact same profileId + registrable domain, or
        // open one in that profileId.
        let existing_id = headless
            .manager()
            .list_sessions()
            .into_iter()
            .find(|session| {
                session.profile_id.as_str() == payload.profile_id
                    && !session.profile_id.is_private()
                    && (payload.tab_id.as_deref() == Some(session.browser_id.as_str())
                        || extract_registrable_domain_from_url(&session.url)
                            .is_ok_and(|reg| reg == payload.registrable_domain))
            })
            .map(|s| s.browser_id);

        let browser_id = match existing_id {
            Some(id) => id,
            None => {
                let opened = headless
                    .open_tab_in_profile(
                        OpenHeadlessTabRequest {
                            url: payload.tab_url.clone(),
                            viewport: Some(DEFAULT_VIEWPORT),
                            profile_id: Some(payload.profile_id.clone()),
                            tab_id: payload.tab_id.clone(),
                            origin_engine: None,
                            is_agent_tab: false,
                        },
                        None,
                        BrowserSecurityContext::Local,
                    )
                    .await
                    .map_err(|e| LoginHandoffError::BrowserUnavailable(e.to_string()))?;
                opened.state.browser_id
            }
        };

        let state = headless
            .manager()
            .get_state(&browser_id)
            .map_err(|e| LoginHandoffError::BrowserUnavailable(e.to_string()))?;
        let tab = state.webview_label.clone();

        // Inject cookies directly in memory through batched CDP Network.setCookies.
        if cef_engine::is_cef_tab(&tab) {
            cef_backend::set_cookies(&tab, &payload.cookies, &payload.tab_url)
                .await
                .map_err(|e| LoginHandoffError::BrowserUnavailable(e.to_string()))?;
        }

        // Ensure the tab is on the target origin before writing localStorage in memory.
        if !payload.local_storage.is_empty() {
            let current_url = headless
                .manager()
                .get_state(&browser_id)
                .map(|s| s.url)
                .unwrap_or_default();
            if !same_web_origin(&current_url, &payload.tab_url) {
                let _ = headless
                    .navigate_tab(&browser_id, &payload.tab_url, BrowserSecurityContext::Local)
                    .await;
            }
            let origin_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            let mut origin_matched = false;
            loop {
                let live_origin = if cef_engine::is_cef_tab(&tab) {
                    cef_backend::eval(&tab, "String(window.location.origin || '')")
                        .await
                        .ok()
                } else {
                    headless
                        .engine()
                        .evaluate(&tab, "String(window.location.origin || '')")
                        .await
                        .ok()
                };
                if live_origin.as_deref().is_some_and(|raw| {
                    same_web_origin(raw.trim().trim_matches('"'), &payload.tab_url)
                }) {
                    origin_matched = true;
                    break;
                }
                if tokio::time::Instant::now() >= origin_deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if origin_matched {
                if let Some(script) =
                    build_local_storage_import_script(&payload.local_storage, &payload.tab_url)
                {
                    let _ = if cef_engine::is_cef_tab(&tab) {
                        cef_backend::eval(&tab, script.as_str()).await.ok()
                    } else {
                        headless.engine().evaluate(&tab, script.as_str()).await.ok()
                    };
                }
            }
        }

        // Clear network ring and load `payload.tab_url` with the newly injected cookies/storage.
        // If opening a brand-new tab before cookie injection already triggered an unauthenticated
        // redirect (e.g. `/dashboard` -> `/login`), navigate back to `payload.tab_url` instead of
        // reloading `/login`.
        if cef_engine::is_cef_tab(&tab) {
            let _ = cdp_automation::network_list(&tab, Some(1), true).await;
        }
        let url_before_reload = headless
            .manager()
            .get_state(&browser_id)
            .map(|s| s.url)
            .unwrap_or_default();
        if url_before_reload == payload.tab_url {
            headless
                .reload_tab(&browser_id)
                .await
                .map_err(|e| LoginHandoffError::BrowserUnavailable(e.to_string()))?;
        } else {
            headless
                .navigate_tab(&browser_id, &payload.tab_url, BrowserSecurityContext::Local)
                .await
                .map_err(|e| LoginHandoffError::BrowserUnavailable(e.to_string()))?;
        }

        // Wait briefly for the reloaded Document response and readyState to settle so slow
        // local or remote pages are not prematurely classified as `Unknown`.
        let reload_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut status_code: Option<u16> = None;
        let mut last_network_gen: Option<u64> = None;
        let is_cef = cef_engine::is_cef_tab(&tab);
        loop {
            if is_cef {
                let network_gen = cdp_automation::network_generation(&tab);
                if last_network_gen != Some(network_gen) {
                    if let Ok(listing) = cdp_automation::network_list(&tab, Some(32), false).await {
                        last_network_gen = Some(cdp_automation::network_generation(&tab));
                        status_code = listing
                            .entries
                            .into_iter()
                            .rev()
                            .find(|entry| {
                                entry.resource_type.as_deref() == Some("Document")
                                    && entry.status.is_some()
                            })
                            .and_then(|entry| entry.status);
                    }
                }
            }
            let still_loading = headless
                .manager()
                .get_state(&browser_id)
                .map(|s| s.loading)
                .unwrap_or(false);
            if (!is_cef || status_code.is_some()) && !still_loading {
                break;
            }
            if tokio::time::Instant::now() >= reload_deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let inspect_raw = if cef_engine::is_cef_tab(&tab) {
            cef_backend::eval(&tab, POST_RELOAD_INSPECT_SCRIPT)
                .await
                .ok()
        } else {
            headless
                .engine()
                .evaluate(&tab, POST_RELOAD_INSPECT_SCRIPT)
                .await
                .ok()
        };
        let fallback_url = headless
            .manager()
            .get_state(&browser_id)
            .map(|s| s.url)
            .unwrap_or_else(|_| payload.tab_url.clone());
        let (final_url, has_password_field_after_reload) = inspect_raw
            .as_deref()
            .and_then(parse_post_reload_inspection)
            .unwrap_or((fallback_url, false));

        Ok(ImportedReloadSummary {
            browser_id: Some(browser_id),
            tab_id: payload.tab_id.clone(),
            inspection: ReloadInspection {
                initial_url: payload.tab_url.clone(),
                final_url,
                status_code,
                has_password_field_after_reload,
            },
        })
    }

    #[cfg(not(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    )))]
    async fn import_via_headless(
        &self,
        _headless: &Arc<HeadlessBrowserBackend>,
        _payload: LoginHandoffPayload,
    ) -> Result<ImportedReloadSummary, LoginHandoffError> {
        Err(LoginHandoffError::BrowserUnavailable(
            "headless Chromium engine is not compiled in this build".into(),
        ))
    }
}

impl LoginHandoffBrowserAdapter for DaemonLoginHandoffBrowserAdapter {
    fn export_tab_state<'a>(
        &'a self,
        browser_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ExportedSiteState, LoginHandoffError>> + Send + 'a>>
    {
        Box::pin(async move {
            if let Some(headless) = self.headless.as_ref() {
                if crate::remote::headless_browser_backend::is_headless_browser_id(browser_id)
                    || headless.manager().get_state(browser_id).is_ok()
                {
                    return self.export_via_headless(headless, browser_id).await;
                }
            }
            self.export_via_gui(browser_id).await
        })
    }

    fn import_and_reload<'a>(
        &'a self,
        payload: LoginHandoffPayload,
    ) -> Pin<Box<dyn Future<Output = Result<ImportedReloadSummary, LoginHandoffError>> + Send + 'a>>
    {
        Box::pin(async move {
            // Try desktop GUI first; fall back to headless browser if no desktop app is attached.
            match self.import_via_gui(payload.clone()).await {
                Ok(summary) => Ok(summary),
                Err(LoginHandoffError::PrivateRefused) => Err(LoginHandoffError::PrivateRefused),
                Err(gui_err) => {
                    if let Some(headless) = self.headless.as_ref() {
                        self.import_via_headless(headless, payload).await
                    } else {
                        Err(gui_err)
                    }
                }
            }
        })
    }
}

/// Parses the JSON string returned by [`LOCAL_STORAGE_ONLY_DUMP_SCRIPT`].
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub fn parse_origin_local_storage_dump(
    raw: &str,
    fallback_url: &str,
) -> Option<OriginLocalStorage> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Dump {
        origin: String,
        entries: BTreeMap<String, String>,
    }
    let unquoted: String = serde_json::from_str(raw).unwrap_or_else(|_| raw.to_owned());
    let parsed: Dump = serde_json::from_str(&unquoted).ok()?;
    let origin = if parsed.origin.starts_with("http://") || parsed.origin.starts_with("https://") {
        parsed.origin
    } else {
        let u = url::Url::parse(fallback_url).ok()?;
        u.origin().ascii_serialization()
    };
    if parsed.entries.is_empty() {
        return None;
    }
    Some(OriginLocalStorage {
        origin,
        entries: parsed.entries,
    })
}

/// Builds an in-memory JS snippet writing ONLY `localStorage` entries whose origin matches
/// `current_url`, guarded atomically inside JS by `window.location.origin === expectedOrigin`.
/// Returns `None` when no entry matches.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub fn build_local_storage_import_script(
    origins: &[OriginLocalStorage],
    current_url: &str,
) -> Option<Zeroizing<String>> {
    let expected_origin = url::Url::parse(current_url)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(|u| u.origin().ascii_serialization())?;
    let expected_origin_json = serde_json::to_string(&expected_origin).ok()?;
    let mut parts = Vec::new();
    for bucket in origins {
        if !same_web_origin(&bucket.origin, current_url) {
            continue;
        }
        for (k, v) in &bucket.entries {
            if let (Ok(k_json), Ok(v_json)) = (serde_json::to_string(k), serde_json::to_string(v)) {
                parts.push(format!("localStorage.setItem({k_json}, {v_json});"));
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(Zeroizing::new(format!(
        "(() => {{\nif (window.location.origin !== {expected_origin_json}) return false;\n{}\nreturn true;\n}})()",
        parts.join("\n")
    )))
}

/// Parses the JSON returned by [`POST_RELOAD_INSPECT_SCRIPT`].
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub fn parse_post_reload_inspection(raw: &str) -> Option<(String, bool)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Inspect {
        final_url: String,
        has_password_field_after_reload: bool,
    }
    let unquoted: String = serde_json::from_str(raw).unwrap_or_else(|_| raw.to_owned());
    let parsed: Inspect = serde_json::from_str(&unquoted).ok()?;
    if parsed.final_url.trim().is_empty() {
        return None;
    }
    Some((parsed.final_url, parsed.has_password_field_after_reload))
}

/// True when both URLs parse to identical http(s) tuple origins.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn same_web_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a.trim()), url::Url::parse(b.trim())) {
        (Ok(a), Ok(b)) => {
            let (oa, ob) = (a.origin(), b.origin());
            oa.is_tuple() && oa == ob
        }
        _ => false,
    }
}

fn map_presence_error(err: PresenceError) -> LoginHandoffError {
    LoginHandoffError::PresenceDenied(err.to_string())
}

fn map_browser_cli_error(code: &str, message: String) -> LoginHandoffError {
    match code {
        LOGIN_HANDOFF_PRIVATE_REFUSED => LoginHandoffError::PrivateRefused,
        LOGIN_HANDOFF_INVALID_DOMAIN => LoginHandoffError::InvalidDomain,
        LOGIN_HANDOFF_DOMAIN_MISMATCH => LoginHandoffError::DomainMismatch,
        "BROWSER_NOT_FOUND" | "WEBVIEW_NOT_FOUND" | "BROWSER_TAB_NOT_FOUND" => {
            LoginHandoffError::NotFound(message)
        }
        _ => LoginHandoffError::BrowserUnavailable(message),
    }
}

fn error_from_remote_code(code: &str) -> LoginHandoffError {
    match code {
        LOGIN_HANDOFF_PRIVATE_REFUSED => LoginHandoffError::PrivateRefused,
        LOGIN_HANDOFF_INVALID_DOMAIN => LoginHandoffError::InvalidDomain,
        LOGIN_HANDOFF_PRESENCE_DENIED => LoginHandoffError::PresenceDenied("denied".into()),
        LOGIN_HANDOFF_EXPIRED => LoginHandoffError::Expired,
        LOGIN_HANDOFF_REPLAYED => LoginHandoffError::Replayed,
        LOGIN_HANDOFF_WRONG_TARGET => LoginHandoffError::WrongTarget,
        LOGIN_HANDOFF_SELF_SIGNED => LoginHandoffError::SelfSigned,
        LOGIN_HANDOFF_UNTRUSTED_SIGNER => LoginHandoffError::UntrustedSigner,
        LOGIN_HANDOFF_BAD_SIGNATURE => LoginHandoffError::BadSignature,
        LOGIN_HANDOFF_DECRYPT_FAILED => LoginHandoffError::DecryptFailed,
        LOGIN_HANDOFF_DOMAIN_MISMATCH => LoginHandoffError::DomainMismatch,
        LOGIN_HANDOFF_FORBIDDEN_TRANSPORT => LoginHandoffError::ForbiddenTransport,
        LOGIN_HANDOFF_INVALID_REQUEST => {
            LoginHandoffError::InvalidRequest("invalid request".into())
        }
        LOGIN_HANDOFF_BROKER_UNAVAILABLE => LoginHandoffError::BrokerUnavailable,
        LOGIN_HANDOFF_TARGET_UNSUPPORTED => LoginHandoffError::TargetUnsupported,
        LOGIN_HANDOFF_BROWSER_UNAVAILABLE => {
            LoginHandoffError::BrowserUnavailable("browser unavailable on target".into())
        }
        LOGIN_HANDOFF_NOT_FOUND => LoginHandoffError::NotFound("not found on target".into()),
        other => LoginHandoffError::Transport(other.to_owned()),
    }
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn system_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
