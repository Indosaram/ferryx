//! NDJSON client bridging `ferryx-hub` browser actions to the `ferryx-browser` desktop
//! authority over `<runtime_dir>/browser.sock` (Unix) or `<runtime_dir>/browser.port` (Windows).
//!
//! Enforces a fail-closed URL/egress policy (blocking RFC1918, CGNAT, link-local, ULA,
//! cloud metadata, IPv4-mapped IPv6, and loopback by default, with DNS rebinding checks and
//! post-redirect final URL re-validation). Loopback origins are permitted only via an exact
//! `scheme://host:port` allowlist (`FERRYX_HUB_BROWSER_LOOPBACK_ORIGINS` or
//! `browser.loopback_allowlist` in hub config).

use std::collections::HashSet;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::error::{HubError, Result};

const RESPONSE_READ_TIMEOUT: Duration = Duration::from_secs(30);
const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SCREENSHOT_BYTES: usize = 32 * 1024 * 1024;

/// A paired controller credential sent beside the transport token (`controllerAuth`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerAuth {
    pub id: String,
    pub secret: String,
}

impl std::fmt::Debug for ControllerAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControllerAuth")
            .field("id", &self.id)
            .field("secret", &"[redacted]")
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControllerClientRecord {
    id: String,
    #[allow(dead_code)]
    label: Option<String>,
    secret: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControllerDefaultSelection {
    id: String,
}

/// Canonical `scheme://host:port` key for an explicitly allowlisted loopback origin.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LoopbackOrigin {
    scheme: String,
    host: String,
    port: u16,
}

impl LoopbackOrigin {
    /// Parses an exact `scheme://host:port` loopback origin.
    ///
    /// Rejects non-http(s) schemes, non-loopback hosts, missing explicit ports, credentials,
    /// non-root paths, queries, and fragments.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let parsed = url::Url::parse(trimmed).map_err(|error| {
            HubError::config(format!("invalid loopback origin `{trimmed}`: {error}"))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(HubError::config(format!(
                "loopback origin `{trimmed}` must use http or https"
            )));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(HubError::config(format!(
                "loopback origin `{trimmed}` must not include credentials"
            )));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(HubError::config(format!(
                "loopback origin `{trimmed}` must not include query or fragment"
            )));
        }
        if !matches!(parsed.path(), "" | "/") {
            return Err(HubError::config(format!(
                "loopback origin `{trimmed}` must not include a path"
            )));
        }
        let port = parsed.port().ok_or_else(|| {
            HubError::config(format!(
                "loopback origin `{trimmed}` must specify an explicit port"
            ))
        })?;
        let host = normalized_loopback_host(parsed.host()).ok_or_else(|| {
            HubError::config(format!(
                "loopback origin `{trimmed}` must target a loopback host (localhost, 127.0.0.0/8, or [::1])"
            ))
        })?;
        Ok(Self {
            scheme: parsed.scheme().to_ascii_lowercase(),
            host,
            port,
        })
    }

    fn from_url(parsed: &url::Url) -> Option<Self> {
        let port = parsed.port_or_known_default()?;
        let host = normalized_loopback_host(parsed.host())?;
        Some(Self {
            scheme: parsed.scheme().to_ascii_lowercase(),
            host,
            port,
        })
    }
}

fn normalized_loopback_host(host: Option<url::Host<&str>>) -> Option<String> {
    match host? {
        url::Host::Domain(domain) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            if normalized == "localhost" {
                Some(normalized)
            } else {
                None
            }
        }
        url::Host::Ipv4(addr) if addr.is_loopback() => Some(addr.to_string()),
        url::Host::Ipv6(addr) if addr.is_loopback() => Some(format!("[{addr}]")),
        _ => None,
    }
}

/// Set of exact `scheme://host:port` loopback origins allowed for hub browser navigation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoopbackAllowlist {
    origins: HashSet<LoopbackOrigin>,
}

impl LoopbackAllowlist {
    /// Builds an allowlist from raw origin strings, ignoring blank entries and failing closed
    /// on malformed or non-loopback entries.
    pub fn from_entries<I, S>(entries: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut origins = HashSet::new();
        for entry in entries {
            let trimmed = entry.as_ref().trim();
            if trimmed.is_empty() {
                continue;
            }
            origins.insert(LoopbackOrigin::parse(trimmed)?);
        }
        Ok(Self { origins })
    }

    /// Parses `FERRYX_HUB_BROWSER_LOOPBACK_ORIGINS` (comma- or whitespace-separated) and
    /// merges `browser.loopback_allowlist` from `FERRYX_HUB_CONFIG` if configured.
    pub fn from_env_and_config() -> Result<Self> {
        let mut raw_entries = Vec::new();
        if let Ok(path) = crate::hub_env::var("FERRYX_HUB_CONFIG") {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                if let Ok(config) = crate::config::HubConfig::from_file(Path::new(trimmed)) {
                    raw_entries.extend(config.browser.loopback_allowlist);
                }
            }
        }
        if let Ok(env_val) = crate::hub_env::var("FERRYX_HUB_BROWSER_LOOPBACK_ORIGINS") {
            for part in env_val.split(|c: char| c == ',' || c.is_whitespace()) {
                let trimmed = part.trim();
                if !trimmed.is_empty() {
                    raw_entries.push(trimmed.to_owned());
                }
            }
        }
        Self::from_entries(raw_entries)
    }

    pub fn is_empty(&self) -> bool {
        self.origins.is_empty()
    }

    pub fn contains_url(&self, parsed: &url::Url) -> bool {
        LoopbackOrigin::from_url(parsed).is_some_and(|origin| self.origins.contains(&origin))
    }
}

/// Pluggable DNS resolver used by [`BrowserBridgeClient`] (real `tokio::net::lookup_host` in
/// production; deterministic mock in unit tests).
pub type DnsResolver = Arc<
    dyn Fn(String, u16) -> Pin<Box<dyn Future<Output = Result<Vec<IpAddr>>> + Send>> + Send + Sync,
>;

fn system_dns_resolver() -> DnsResolver {
    Arc::new(|host: String, port: u16| {
        Box::pin(async move {
            let lookup = tokio::time::timeout(
                DNS_LOOKUP_TIMEOUT,
                tokio::net::lookup_host((host.as_str(), port)),
            )
            .await
            .map_err(|_| {
                HubError::message(format!(
                    "browser navigation DNS lookup timed out for `{host}`"
                ))
            })?
            .map_err(|error| {
                HubError::message(format!(
                    "browser navigation DNS lookup failed for `{host}`: {error}"
                ))
            })?;
            let ips: Vec<IpAddr> = lookup.map(|addr| addr.ip()).collect();
            if ips.is_empty() {
                return Err(HubError::message(format!(
                    "browser navigation DNS lookup returned no addresses for `{host}`"
                )));
            }
            Ok(ips)
        })
    })
}

/// Runtime paths and security policy for the hub-to-`ferryx-browser` NDJSON bridge.
#[derive(Clone)]
pub struct BrowserBridgeConfig {
    pub runtime_dir: PathBuf,
    pub controllers_dir: Option<PathBuf>,
    pub controller_id: Option<String>,
    pub loopback_allowlist: LoopbackAllowlist,
    pub allowed_upload_roots: Vec<PathBuf>,
    pub dns_resolver: DnsResolver,
}

impl BrowserBridgeConfig {
    /// Builds configuration from the current process / hub environment.
    pub fn from_env() -> Result<Self> {
        let runtime_dir = default_runtime_dir();
        let controllers_dir = default_controllers_dir();
        let controller_id = crate::hub_env::var("FERRYX_BROWSER_CONTROLLER")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let loopback_allowlist = LoopbackAllowlist::from_env_and_config()?;
        let allowed_upload_roots = default_allowed_upload_roots();
        Ok(Self {
            runtime_dir,
            controllers_dir,
            controller_id,
            loopback_allowlist,
            allowed_upload_roots,
            dns_resolver: system_dns_resolver(),
        })
    }

    pub fn token_path(&self) -> PathBuf {
        self.runtime_dir.join("browser.token")
    }

    #[cfg(unix)]
    pub fn endpoint_path(&self) -> PathBuf {
        self.runtime_dir.join("browser.sock")
    }

    #[cfg(not(unix))]
    pub fn endpoint_path(&self) -> PathBuf {
        self.runtime_dir.join("browser.port")
    }

    pub fn screenshots_dir(&self) -> PathBuf {
        self.runtime_dir.join("hub-screenshots")
    }
}

/// Returns the Ferryx runtime directory matching `src-tauri/src/daemon/server.rs`.
#[cfg(unix)]
pub fn default_runtime_dir() -> PathBuf {
    if let Some(dir) = crate::hub_env::var_os("FERRYX_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    // SAFETY: `libc::getuid` is a stateless POSIX syscall wrapper taking no arguments.
    let uid = unsafe { libc::getuid() };
    let suffix = if cfg!(debug_assertions) { "-dev" } else { "" };
    PathBuf::from(format!("/tmp/ferryx-{uid}{suffix}"))
}

#[cfg(not(unix))]
pub fn default_runtime_dir() -> PathBuf {
    if let Some(dir) = crate::hub_env::var_os("FERRYX_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    crate::hub_env::var_os("LOCALAPPDATA")
        .or_else(|| crate::hub_env::var_os("TEMP"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\ProgramData"))
        .join("Ferryx")
        .join(if cfg!(debug_assertions) {
            "runtime-dev"
        } else {
            "runtime"
        })
}

/// Returns `<data>/browser/controllers` matching `src-tauri/src/browser/agent/client.rs`.
pub fn default_controllers_dir() -> Option<PathBuf> {
    default_data_dir().map(|dir| dir.join("browser").join("controllers"))
}

fn default_data_dir() -> Option<PathBuf> {
    if let Some(dir) = crate::hub_env::var_os("FERRYX_DATA_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    #[cfg(windows)]
    {
        crate::hub_env::var_os("LOCALAPPDATA")
            .filter(|d| !d.is_empty())
            .map(|base| PathBuf::from(base).join("Ferryx"))
            .or_else(|| {
                crate::hub_env::var_os("USERPROFILE")
                    .filter(|d| !d.is_empty())
                    .map(|base| PathBuf::from(base).join(".ferryx"))
            })
    }
    #[cfg(not(windows))]
    {
        crate::hub_env::home_dir().map(|base| base.join(".ferryx"))
    }
}

fn default_allowed_upload_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(extra) = crate::hub_env::var("FERRYX_HUB_UPLOAD_ROOTS") {
        for path in std::env::split_paths(&extra) {
            if !path.as_os_str().is_empty() {
                roots.push(path);
            }
        }
    }
    roots.extend(crate::hub_env::workspace_root());
    roots
}

/// Loads paired controller auth from `<data>/browser/controllers/`. Returns `Ok(None)` if no
/// controller is paired yet.
pub fn load_controller_auth(
    controllers_dir: &Path,
    explicit_id: Option<&str>,
) -> Result<Option<ControllerAuth>> {
    let id = match explicit_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => id.to_owned(),
        None => match std::fs::read(controllers_dir.join("default.json")) {
            Ok(bytes) => {
                serde_json::from_slice::<ControllerDefaultSelection>(&bytes)
                    .map_err(|error| {
                        HubError::message(format!(
                            "unreadable browser controller selection: {error}"
                        ))
                    })?
                    .id
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(HubError::message(format!(
                    "failed to read browser controller selection: {error}"
                )));
            }
        },
    };
    if uuid::Uuid::parse_str(&id).is_err() {
        return Err(HubError::message(format!(
            "`{id}` is not a valid controller id"
        )));
    }
    let client_file = controllers_dir.join("client").join(format!("{id}.json"));
    let bytes = std::fs::read(&client_file).map_err(|error| {
        HubError::message(format!("browser controller {id} is not paired: {error}"))
    })?;
    let record: ControllerClientRecord = serde_json::from_slice(&bytes).map_err(|error| {
        HubError::message(format!("unreadable browser controller {id}: {error}"))
    })?;
    Ok(Some(ControllerAuth {
        id: record.id,
        secret: record.secret,
    }))
}

fn read_token_file(path: &Path) -> Result<String> {
    let token = std::fs::read_to_string(path).map_err(|error| {
        HubError::message(format!(
            "ferryx-browser is not running (could not read {}): {error}",
            path.display()
        ))
    })?;
    let token = token.trim().to_owned();
    if token.is_empty() {
        return Err(HubError::message(format!(
            "invalid browser token in {}: token is empty",
            path.display()
        )));
    }
    Ok(token)
}

/// Validates a public HTTP(S) URL with an empty loopback allowlist (synchronous host/IP check).
pub fn validate_public_http_url(raw: &str) -> Result<String> {
    validate_url_syntax_and_host(raw, &LoopbackAllowlist::default()).map(|(url, _)| url)
}

/// Synchronous URL/host/IP validation against the egress policy and loopback allowlist.
/// Returns `(serialized_url, is_allowlisted_loopback)`.
pub fn validate_url_syntax_and_host(
    raw: &str,
    allowlist: &LoopbackAllowlist,
) -> Result<(String, bool)> {
    let parsed = url::Url::parse(raw)
        .map_err(|error| HubError::message(format!("invalid URL: {raw}: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(HubError::message(
            "browser navigation only supports http and https URLs",
        ));
    }
    if allowlist.contains_url(&parsed) {
        return Ok((parsed.as_str().to_owned(), true));
    }
    let blocked = match parsed.host() {
        Some(url::Host::Domain(domain)) => is_blocked_domain(domain),
        Some(url::Host::Ipv4(addr)) => is_blocked_ipv4(addr),
        Some(url::Host::Ipv6(addr)) => is_blocked_ipv6(addr),
        None => true,
    };
    if blocked {
        return Err(HubError::message(
            "browser navigation refuses loopback, link-local, metadata, and private hosts",
        ));
    }
    Ok((parsed.as_str().to_owned(), false))
}

/// Async fail-closed URL validation including DNS resolution checks for non-allowlisted domains
/// (guards against DNS rebinding to loopback, RFC1918, CGNAT, link-local, ULA, or metadata IPs).
pub async fn validate_url_with_dns(
    raw: &str,
    allowlist: &LoopbackAllowlist,
    resolver: &DnsResolver,
) -> Result<String> {
    let (normalized, allowlisted) = validate_url_syntax_and_host(raw, allowlist)?;
    if allowlisted {
        return Ok(normalized);
    }
    let parsed = url::Url::parse(&normalized)
        .map_err(|error| HubError::message(format!("invalid URL: {normalized}: {error}")))?;
    if let Some(url::Host::Domain(domain)) = parsed.host() {
        let port = parsed.port_or_known_default().unwrap_or(80);
        let ips = (resolver)(domain.to_owned(), port).await?;
        validate_resolved_ips(domain, &ips)?;
    }
    Ok(normalized)
}

/// Verifies every resolved IP for a non-allowlisted domain is public and routable.
pub fn validate_resolved_ips(domain: &str, ips: &[IpAddr]) -> Result<()> {
    if ips.is_empty() {
        return Err(HubError::message(format!(
            "browser navigation refused `{domain}`: DNS returned no addresses"
        )));
    }
    for ip in ips {
        if is_blocked_ip(*ip) {
            return Err(HubError::message(format!(
                "browser navigation refused `{domain}`: resolved to blocked private/loopback address {ip}"
            )));
        }
    }
    Ok(())
}

fn is_blocked_domain(domain: &str) -> bool {
    crate::ssrf::is_blocked_domain(domain)
}

pub fn is_blocked_ip(ip: IpAddr) -> bool {
    crate::ssrf::is_blocked_ip(ip)
}

pub fn is_blocked_ipv4(addr: Ipv4Addr) -> bool {
    crate::ssrf::is_blocked_ipv4(addr)
}

pub fn is_blocked_ipv6(addr: Ipv6Addr) -> bool {
    crate::ssrf::is_blocked_ipv6(addr)
}

/// Validates that `raw_path` is an existing regular file strictly inside one of
/// `allowed_roots`.
pub fn validate_upload_path(raw_path: &str, allowed_roots: &[PathBuf]) -> Result<PathBuf> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(HubError::message("missing 'path' for browser upload"));
    }
    if allowed_roots.is_empty() {
        return Err(HubError::message(
            "browser upload refused: no allowed workspace roots are configured",
        ));
    }
    let candidate = Path::new(trimmed);
    let canonical = std::fs::canonicalize(candidate).map_err(|error| {
        HubError::message(format!(
            "browser upload refused: `{trimmed}` does not exist or cannot be resolved: {error}"
        ))
    })?;
    let metadata = std::fs::metadata(&canonical).map_err(|error| {
        HubError::message(format!(
            "browser upload refused: cannot inspect `{}`: {error}",
            canonical.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(HubError::message(format!(
            "browser upload refused: `{}` is not a regular file",
            canonical.display()
        )));
    }
    let within_allowed = allowed_roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .map(|canonical_root| canonical.starts_with(&canonical_root))
            .unwrap_or(false)
    });
    if !within_allowed {
        return Err(HubError::message(format!(
            "browser upload refused: `{}` is outside allowed workspace roots",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Client speaking the `ferryx-browser` NDJSON control protocol.
#[derive(Clone)]
pub struct BrowserBridgeClient {
    config: BrowserBridgeConfig,
}

impl BrowserBridgeClient {
    pub fn new(config: BrowserBridgeConfig) -> Self {
        Self { config }
    }

    pub fn from_env() -> Result<Self> {
        Ok(Self::new(BrowserBridgeConfig::from_env()?))
    }

    /// Executes one hub browser action (`navigate`, `snapshot`, `eval`, `screenshot`, `upload`).
    pub async fn execute(&self, args: &Value) -> Result<Value> {
        if let Some(raw_host) = args.get("host") {
            if !raw_host.is_null() {
                let Some(host) = raw_host.as_str() else {
                    return Err(HubError::config(
                        "invalid `host` value for browser bridge: expected string or null",
                    ));
                };
                let trimmed = host.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("local") {
                    return Err(HubError::config(format!(
                        "remote-host browser bridge execution (`host={trimmed}`) is not supported yet; omit `host` or use `local`"
                    )));
                }
            }
        }
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| HubError::message("missing 'action'"))?;
        match action {
            "navigate" => self.action_navigate(args).await,
            "snapshot" => self.action_snapshot(args).await,
            "eval" => self.action_eval(args).await,
            "screenshot" => self.action_screenshot(args).await,
            "upload" => self.action_upload(args).await,
            other => Err(HubError::message(format!(
                "unknown browser action: {other}"
            ))),
        }
    }

    async fn action_navigate(&self, args: &Value) -> Result<Value> {
        let raw_url = args
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| HubError::message("missing 'url'"))?;
        let validated_url = validate_url_with_dns(
            raw_url,
            &self.config.loopback_allowlist,
            &self.config.dns_resolver,
        )
        .await?;

        let requested_id = extract_browser_id(args);
        let (browser_id, mut final_url, raw_response, opened_new) = if let Some(id) = requested_id {
            let resp = self
                .send_command(json!({
                    "command": "navigate",
                    "browserId": id,
                    "url": validated_url,
                }))
                .await?;
            let reported_url = extract_response_url(&resp);
            (id, reported_url, resp, false)
        } else {
            let incognito = args
                .get("incognito")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut open_cmd = json!({
                "command": "open",
                "url": validated_url,
            });
            if incognito {
                open_cmd["incognito"] = Value::Bool(true);
            } else if let Some(profile) = args
                .get("profile")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                open_cmd["profile"] = Value::String(profile.to_owned());
            }
            let resp = self.send_command(open_cmd).await?;
            let id = resp
                .get("browser")
                .and_then(|b| b.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    HubError::message("ferryx-browser did not return a browser id for open")
                })?;
            let reported_url = extract_response_url(&resp);
            (id, reported_url, resp, true)
        };

        if final_url.is_none() {
            final_url = self.fetch_tab_url(&browser_id).await?;
        }
        let Some(final_url) = final_url else {
            if opened_new {
                let _ = self.best_effort_close(&browser_id).await;
            }
            return Err(HubError::message(
                "ferryx-browser did not report a final URL after navigation; refusing fail-closed",
            ));
        };

        if let Err(error) = validate_url_with_dns(
            &final_url,
            &self.config.loopback_allowlist,
            &self.config.dns_resolver,
        )
        .await
        {
            if opened_new {
                let _ = self.best_effort_close(&browser_id).await;
            }
            return Err(HubError::message(format!(
                "browser navigation blocked after redirect to disallowed origin: {error}"
            )));
        }

        Ok(json!({
            "status": "navigated",
            "browser_id": browser_id,
            "url": final_url,
            "tab": raw_response.get("browser").cloned().unwrap_or(Value::Null),
        }))
    }

    async fn action_snapshot(&self, args: &Value) -> Result<Value> {
        let Some(browser_id) = extract_browser_id(args) else {
            let resp = self.send_command(json!({"command": "list"})).await?;
            let sessions = resp
                .get("sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = sessions.len();
            return Ok(json!({
                "active_pages_count": count,
                "pages": sessions,
            }));
        };

        let mode = args
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let resp = if mode.eq_ignore_ascii_case("text") {
            let mut cmd = json!({
                "command": "snapshotText",
                "browserId": browser_id,
            });
            if let Some(max_chars) = args
                .get("max_chars")
                .or_else(|| args.get("maxChars"))
                .and_then(Value::as_u64)
            {
                cmd["maxChars"] = json!(max_chars);
            }
            self.send_command(cmd).await?
        } else {
            self.send_command(json!({
                "command": "snapshot",
                "browserId": browser_id,
            }))
            .await?
        };

        if let Some(page_url) = extract_response_url(&resp) {
            validate_url_with_dns(
                &page_url,
                &self.config.loopback_allowlist,
                &self.config.dns_resolver,
            )
            .await
            .map_err(|error| {
                HubError::message(format!(
                    "browser snapshot blocked for disallowed origin: {error}"
                ))
            })?;
        }

        Ok(resp)
    }

    async fn action_eval(&self, args: &Value) -> Result<Value> {
        let script = args
            .get("script")
            .and_then(Value::as_str)
            .ok_or_else(|| HubError::message("missing 'script'"))?;
        let browser_id = self.resolve_target_browser_id(args).await?;
        let resp = self
            .send_command(json!({
                "command": "eval",
                "browserId": browser_id,
                "script": script,
            }))
            .await?;
        Ok(json!({
            "status": "evaluated",
            "browser_id": browser_id,
            "result": resp.get("result").cloned().unwrap_or(Value::Null),
            "truncated": resp.get("truncated").and_then(Value::as_bool).unwrap_or(false),
        }))
    }

    async fn action_screenshot(&self, args: &Value) -> Result<Value> {
        let browser_id = self.resolve_target_browser_id(args).await?;
        let dir = self.config.screenshots_dir();
        create_private_dir(&dir)?;
        let filename = format!("shot-{}.png", uuid::Uuid::new_v4());
        let out_path = dir.join(filename);
        let out_path_str = out_path.to_string_lossy().into_owned();

        let resp = self
            .send_command(json!({
                "command": "screenshot",
                "browserId": browser_id,
                "outPath": out_path_str,
            }))
            .await?;

        let saved_path_str = resp
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or(&out_path_str);
        let canonical_dir = std::fs::canonicalize(&dir).map_err(|error| {
            HubError::message(format!(
                "failed to resolve screenshot directory {}: {error}",
                dir.display()
            ))
        })?;
        let canonical_saved = std::fs::canonicalize(saved_path_str).map_err(|error| {
            HubError::message(format!(
                "ferryx-browser screenshot file not readable at `{saved_path_str}`: {error}"
            ))
        })?;
        if !canonical_saved.starts_with(&canonical_dir) {
            return Err(HubError::message(
                "ferryx-browser returned a screenshot path outside hub-screenshots",
            ));
        }

        let bytes = tokio::fs::read(&canonical_saved).await.map_err(|error| {
            HubError::message(format!(
                "failed to read screenshot {}: {error}",
                canonical_saved.display()
            ))
        })?;
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            return Err(HubError::message(format!(
                "screenshot exceeded maximum size ({} bytes)",
                MAX_SCREENSHOT_BYTES
            )));
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);

        Ok(json!({
            "status": "screenshot_saved",
            "browser_id": browser_id,
            "path": canonical_saved.to_string_lossy(),
            "mime_type": "image/png",
            "bytes": bytes.len(),
            "base64": encoded,
        }))
    }

    async fn action_upload(&self, args: &Value) -> Result<Value> {
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| HubError::message("missing 'path'"))?;
        let reference = args
            .get("reference")
            .or_else(|| args.get("ref"))
            .and_then(Value::as_str)
            .ok_or_else(|| HubError::message("missing 'reference'"))?;
        let generation = args.get("generation").and_then(Value::as_u64);
        let validated_path = validate_upload_path(raw_path, &self.config.allowed_upload_roots)?;
        let browser_id = self.resolve_target_browser_id(args).await?;

        let mut cmd = json!({
            "command": "upload",
            "browserId": browser_id,
            "path": validated_path.to_string_lossy(),
            "reference": reference,
        });
        if let Some(generation) = generation {
            cmd["generation"] = json!(generation);
        }
        let resp = self.send_command(cmd).await?;
        Ok(resp)
    }

    async fn resolve_target_browser_id(&self, args: &Value) -> Result<String> {
        if let Some(id) = extract_browser_id(args) {
            return Ok(id);
        }
        let resp = self.send_command(json!({"command": "identify"})).await?;
        if let Some(id) = resp
            .get("browser")
            .and_then(|b| b.get("id"))
            .and_then(Value::as_str)
        {
            return Ok(id.to_owned());
        }
        Err(HubError::message(
            "missing 'browser_id' and no active ferryx-browser session was identified",
        ))
    }

    async fn fetch_tab_url(&self, browser_id: &str) -> Result<Option<String>> {
        let resp = self.send_command(json!({"command": "list"})).await?;
        let Some(sessions) = resp.get("sessions").and_then(Value::as_array) else {
            return Ok(None);
        };
        for session in sessions {
            if session.get("id").and_then(Value::as_str) == Some(browser_id) {
                if let Some(url) = session.get("url").and_then(Value::as_str) {
                    return Ok(Some(url.to_owned()));
                }
            }
        }
        Ok(None)
    }

    async fn best_effort_close(&self, browser_id: &str) -> Result<()> {
        let _ = self
            .send_command(json!({
                "command": "close",
                "browserId": browser_id,
            }))
            .await?;
        Ok(())
    }

    async fn send_command(&self, mut command: Value) -> Result<Value> {
        let token = read_token_file(&self.config.token_path())?;
        let controller_auth = match &self.config.controllers_dir {
            Some(dir) => load_controller_auth(dir, self.config.controller_id.as_deref())?,
            None => None,
        };

        let obj = command.as_object_mut().ok_or_else(|| {
            HubError::message("internal error: browser bridge command must be a JSON object")
        })?;
        obj.insert("token".to_owned(), Value::String(token));
        if let Some(auth) = controller_auth {
            obj.insert(
                "controllerAuth".to_owned(),
                serde_json::to_value(auth).map_err(|error| {
                    HubError::message(format!("failed to serialize controllerAuth: {error}"))
                })?,
            );
        }

        let raw_line = self.send_envelope_line(&command).await?;
        let parsed: Value = serde_json::from_str(raw_line.trim()).map_err(|error| {
            HubError::message(format!(
                "invalid JSON response from ferryx-browser: {error}"
            ))
        })?;
        if parsed.get("type").and_then(Value::as_str) == Some("error") {
            let code = parsed
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("BROWSER_ERROR")
                .to_owned();
            let message = parsed
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("ferryx-browser rejected request")
                .to_owned();
            let details = parsed.get("details").cloned().filter(|v| !v.is_null());
            return Err(HubError::BrowserRejected {
                code,
                message,
                details,
            });
        }
        Ok(parsed)
    }

    #[cfg(unix)]
    async fn send_envelope_line(&self, envelope: &Value) -> Result<String> {
        let socket_path = self.config.endpoint_path();
        let stream = tokio::net::UnixStream::connect(&socket_path)
            .await
            .map_err(|error| {
                HubError::message(format!(
                    "ferryx-browser socket {} is not reachable: {error}",
                    socket_path.display()
                ))
            })?;
        send_ndjson_over_stream(stream, envelope).await
    }

    #[cfg(not(unix))]
    async fn send_envelope_line(&self, envelope: &Value) -> Result<String> {
        let port_path = self.config.endpoint_path();
        let raw_port = std::fs::read_to_string(&port_path).map_err(|error| {
            HubError::message(format!(
                "ferryx-browser port file {} is not readable: {error}",
                port_path.display()
            ))
        })?;
        let port: u16 = raw_port.trim().parse().map_err(|error| {
            HubError::message(format!("invalid port in {}: {error}", port_path.display()))
        })?;
        let stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(|error| {
                HubError::message(format!(
                    "ferryx-browser loopback port {port} is not reachable: {error}"
                ))
            })?;
        send_ndjson_over_stream(stream, envelope).await
    }
}

async fn send_ndjson_over_stream<S>(stream: S, envelope: &Value) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut payload = serde_json::to_string(envelope)
        .map_err(|error| HubError::message(format!("failed to encode browser request: {error}")))?;
    payload.push('\n');
    writer
        .write_all(payload.as_bytes())
        .await
        .map_err(|error| HubError::message(format!("browser bridge write failed: {error}")))?;
    writer
        .flush()
        .await
        .map_err(|error| HubError::message(format!("browser bridge flush failed: {error}")))?;

    let response = tokio::time::timeout(RESPONSE_READ_TIMEOUT, async move {
        let mut limited = reader.take((MAX_RESPONSE_BYTES + 1) as u64);
        let mut buf_reader = BufReader::new(&mut limited);
        let mut line = String::new();
        let read = buf_reader
            .read_line(&mut line)
            .await
            .map_err(|error| HubError::message(format!("browser bridge read failed: {error}")))?;
        if read == 0 {
            return Err(HubError::message(
                "ferryx-browser closed the connection without a response",
            ));
        }
        if line.len() > MAX_RESPONSE_BYTES {
            return Err(HubError::message(format!(
                "ferryx-browser response exceeded {MAX_RESPONSE_BYTES} bytes"
            )));
        }
        Ok(line)
    })
    .await
    .map_err(|_| HubError::message("ferryx-browser timed out waiting for response"))??;

    Ok(response)
}

fn extract_browser_id(args: &Value) -> Option<String> {
    args.get("browser_id")
        .or_else(|| args.get("browserId"))
        .or_else(|| args.get("tab_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn extract_response_url(resp: &Value) -> Option<String> {
    resp.get("url")
        .and_then(Value::as_str)
        .or_else(|| {
            resp.get("browser")
                .and_then(|b| b.get("url"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            resp.get("snapshot")
                .and_then(|s| s.get("url"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
}

fn create_private_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|error| HubError::message(format!("failed to create {}: {error}", dir.display())))
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    static TEST_CLIENT: BrowserBridgeClient;
}

/// Runs `future` with `client` as the bridge client used by [`execute`] in this task (tests).
#[cfg(any(test, feature = "test-support"))]
pub async fn with_test_client<F: Future>(client: BrowserBridgeClient, future: F) -> F::Output {
    TEST_CLIENT.scope(client, future).await
}

/// Executes one hub browser action using the default environment-configured bridge.
pub async fn execute(args: &Value) -> Result<Value> {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok(client) = TEST_CLIENT.try_with(Clone::clone) {
        return client.execute(args).await;
    }
    let client = BrowserBridgeClient::from_env()?;
    client.execute(args).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_resolver(entries: Vec<(&'static str, Vec<IpAddr>)>) -> DnsResolver {
        let map: std::collections::HashMap<String, Vec<IpAddr>> = entries
            .into_iter()
            .map(|(host, ips)| (host.to_owned(), ips))
            .collect();
        Arc::new(move |host: String, _port: u16| {
            let result = map
                .get(&host)
                .cloned()
                .ok_or_else(|| HubError::message(format!("mock DNS has no record for `{host}`")));
            Box::pin(async move { result })
        })
    }

    #[test]
    fn egress_policy_blocks_loopback_private_cgnat_metadata_and_v4_mapped_v6() {
        let allowlist = LoopbackAllowlist::default();
        for raw in [
            "http://127.0.0.1:8080",
            "http://127.0.0.1/secret",
            "http://localhost:3000/",
            "http://[::1]:3000/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/latest/meta-data",
            "http://100.64.0.1/",
            "http://100.127.255.254/",
            "http://169.254.169.254/latest/meta-data",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://[fc00::1]/",
            "http://[fd12:3456::1]/",
            "http://[fe80::1]/",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_url_syntax_and_host(raw, &allowlist).is_err(),
                "{raw} must be refused"
            );
        }
    }

    #[test]
    fn loopback_allowlist_permits_only_exact_scheme_host_port() {
        let allowlist = LoopbackAllowlist::from_entries(["http://localhost:3000"]).unwrap();
        let (normalized, is_allowlisted) =
            validate_url_syntax_and_host("http://localhost:3000/dashboard?tab=1", &allowlist)
                .unwrap();
        assert_eq!(normalized, "http://localhost:3000/dashboard?tab=1");
        assert!(is_allowlisted);

        // Wrong port, wrong scheme, or different loopback representation must fail closed.
        for raw in [
            "http://localhost:8080/",
            "https://localhost:3000/",
            "http://127.0.0.1:3000/",
            "http://127.0.0.1:8080/",
            "http://[::1]:3000/",
        ] {
            assert!(
                validate_url_syntax_and_host(raw, &allowlist).is_err(),
                "{raw} must not match http://localhost:3000 allowlist"
            );
        }

        // Non-loopback entries cannot be added to the loopback allowlist.
        assert!(LoopbackAllowlist::from_entries(["http://10.0.0.1:3000"]).is_err());
        assert!(LoopbackAllowlist::from_entries(["http://localhost"]).is_err());
    }

    #[tokio::test]
    async fn dns_rebinding_to_loopback_or_cgnat_is_refused() {
        let allowlist = LoopbackAllowlist::default();
        let resolver = mock_resolver(vec![
            (
                "rebind-loopback.example",
                vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
            ),
            (
                "rebind-cgnat.example",
                vec![IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))],
            ),
            (
                "public.example",
                vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
            ),
        ]);

        assert!(
            validate_url_with_dns("https://rebind-loopback.example/", &allowlist, &resolver)
                .await
                .is_err()
        );
        assert!(
            validate_url_with_dns("https://rebind-cgnat.example/", &allowlist, &resolver)
                .await
                .is_err()
        );
        assert_eq!(
            validate_url_with_dns("https://public.example/ok", &allowlist, &resolver)
                .await
                .unwrap(),
            "https://public.example/ok"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mock_unix_socket_supports_navigate_snapshot_eval_screenshot_upload_and_blocks_redirects(
    ) {
        use std::sync::Mutex;

        let dir = crate::test_dirs::ShortDir::new("br");
        let runtime_dir = dir.join("rt");
        let data_dir = dir.join("data");
        let workspace_dir = dir.join("ws");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(data_dir.join("client")).unwrap();
        std::fs::create_dir_all(&workspace_dir).unwrap();

        // Write transport token and paired controller auth.
        std::fs::write(runtime_dir.join("browser.token"), "secret-tok-123\n").unwrap();
        let controller_id = "11111111-2222-4333-8444-555555555555";
        std::fs::write(
            data_dir.join("default.json"),
            json!({"id": controller_id}).to_string(),
        )
        .unwrap();
        std::fs::write(
            data_dir
                .join("client")
                .join(format!("{controller_id}.json")),
            json!({"id": controller_id, "label": "hub", "secret": "ctrl-secret"}).to_string(),
        )
        .unwrap();

        // Create an allowed upload file and a disallowed file outside the workspace.
        let upload_file = workspace_dir.join("fixture.txt");
        std::fs::write(&upload_file, b"hello upload").unwrap();
        let outside_file = dir.join("outside.txt");
        std::fs::write(&outside_file, b"forbidden").unwrap();

        let sock_path = runtime_dir.join("browser.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let recorded_srv = recorded.clone();

        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let recorded_conn = recorded_srv.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = tokio::io::split(stream);
                    let mut buf_reader = BufReader::new(reader);
                    let mut line = String::new();
                    if buf_reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    assert_eq!(req["token"], "secret-tok-123");
                    assert_eq!(
                        req["controllerAuth"]["id"],
                        "11111111-2222-4333-8444-555555555555"
                    );
                    assert_eq!(req["controllerAuth"]["secret"], "ctrl-secret");
                    recorded_conn.lock().unwrap().push(req.clone());

                    let reply = match req["command"].as_str().unwrap_or("") {
                        "open" => {
                            let url = req["url"].as_str().unwrap_or("");
                            let final_url = if url.contains("redirect-loopback") {
                                "http://127.0.0.1:8080/internal-admin"
                            } else {
                                url
                            };
                            json!({
                                "type": "opened",
                                "browser": {
                                    "id": "tab-42",
                                    "url": final_url,
                                    "title": "Test Page"
                                }
                            })
                        }
                        "navigate" => json!({"type": "navigated"}),
                        "close" => json!({"type": "closed"}),
                        "list" => json!({
                            "type": "list",
                            "sessions": [{"id": "tab-42", "url": "http://localhost:3000/app", "title": "App"}]
                        }),
                        "snapshot" => json!({
                            "type": "snapshot",
                            "snapshot": {"url": "http://localhost:3000/app", "title": "App", "elements": []}
                        }),
                        "eval" => json!({
                            "type": "evaluated",
                            "result": "42",
                            "truncated": false
                        }),
                        "screenshot" => {
                            let out_path = req["outPath"].as_str().unwrap();
                            std::fs::write(out_path, b"\x89PNG\r\n\x1a\nmock").unwrap();
                            json!({"type": "screenshotSaved", "path": out_path})
                        }
                        "upload" => json!({
                            "type": "uploaded",
                            "browserId": req["browserId"],
                            "name": "fixture.txt",
                            "bytes": 12,
                            "sha256": "deadbeef"
                        }),
                        other => json!({"type": "error", "code": "UNKNOWN", "message": other}),
                    };
                    let mut out = serde_json::to_string(&reply).unwrap();
                    out.push('\n');
                    let _ = writer.write_all(out.as_bytes()).await;
                    let _ = writer.flush().await;
                });
            }
        });

        let client = BrowserBridgeClient::new(BrowserBridgeConfig {
            runtime_dir: runtime_dir.clone(),
            controllers_dir: Some(data_dir),
            controller_id: None,
            loopback_allowlist: LoopbackAllowlist::from_entries(["http://localhost:3000"]).unwrap(),
            allowed_upload_roots: vec![workspace_dir],
            dns_resolver: mock_resolver(vec![(
                "example.com",
                vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
            )]),
        });

        // 1. Allowlisted loopback navigation succeeds and forwards profile / incognito options.
        let nav = client
            .execute(&json!({
                "action": "navigate",
                "url": "http://localhost:3000/app",
                "profile": "work"
            }))
            .await
            .unwrap();
        assert_eq!(nav["status"], "navigated");
        assert_eq!(nav["browser_id"], "tab-42");
        assert_eq!(nav["url"], "http://localhost:3000/app");
        {
            let log = recorded.lock().unwrap();
            let last_open = log.last().unwrap();
            assert_eq!(last_open["command"], "open");
            assert_eq!(last_open["profile"], "work");
            assert!(last_open.get("incognito").is_none());
        }

        // Incognito open forwards incognito=true and strips any profile field.
        let incog_nav = client
            .execute(&json!({
                "action": "navigate",
                "url": "http://localhost:3000/app",
                "profile": "work",
                "incognito": true
            }))
            .await
            .unwrap();
        assert_eq!(incog_nav["status"], "navigated");
        {
            let log = recorded.lock().unwrap();
            let last_open = log.last().unwrap();
            assert_eq!(last_open["command"], "open");
            assert_eq!(last_open["incognito"], true);
            assert!(last_open.get("profile").is_none());
        }

        // 2. Non-allowlisted loopback / CGNAT / metadata / v4-mapped v6 are rejected before socket.
        for blocked in [
            "http://127.0.0.1:8080",
            "http://[::ffff:127.0.0.1]/",
            "http://100.64.0.1/",
            "http://169.254.169.254/latest/meta-data",
        ] {
            assert!(
                client
                    .execute(&json!({"action": "navigate", "url": blocked}))
                    .await
                    .is_err(),
                "{blocked} must be refused"
            );
        }

        // 3. Post-redirect to non-allowlisted loopback is caught and rejected fail-closed.
        let redir_err = client
            .execute(&json!({"action": "navigate", "url": "https://example.com/redirect-loopback"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(redir_err.contains("redirect"));

        // 4. Snapshot succeeds for allowlisted page.
        let snap = client
            .execute(&json!({"action": "snapshot", "browser_id": "tab-42"}))
            .await
            .unwrap();
        assert_eq!(snap["type"], "snapshot");

        // 5. Eval forwards script and returns result.
        let eval = client
            .execute(&json!({"action": "eval", "browser_id": "tab-42", "script": "21 * 2"}))
            .await
            .unwrap();
        assert_eq!(eval["result"], "42");

        // 6. Screenshot saves under hub-screenshots and returns base64 + path metadata.
        let shot = client
            .execute(&json!({"action": "screenshot", "browser_id": "tab-42"}))
            .await
            .unwrap();
        assert_eq!(shot["status"], "screenshot_saved");
        assert_eq!(shot["mime_type"], "image/png");
        assert_eq!(shot["bytes"], 12);
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(shot["base64"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, b"\x89PNG\r\n\x1a\nmock");

        // 7. Upload forwards path/reference/generation for workspace file and rejects outside file.
        let up = client
            .execute(&json!({
                "action": "upload",
                "browser_id": "tab-42",
                "path": upload_file.to_string_lossy(),
                "reference": "e12",
                "generation": 3
            }))
            .await
            .unwrap();
        assert_eq!(up["type"], "uploaded");
        assert_eq!(up["name"], "fixture.txt");

        assert!(client
            .execute(&json!({
                "action": "upload",
                "browser_id": "tab-42",
                "path": outside_file.to_string_lossy(),
                "reference": "e12"
            }))
            .await
            .is_err());

        server.abort();
    }

    #[tokio::test]
    async fn non_local_host_fails_closed_before_touching_local_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let client = BrowserBridgeClient::new(BrowserBridgeConfig {
            runtime_dir: dir.path().to_path_buf(),
            controllers_dir: None,
            controller_id: None,
            loopback_allowlist: LoopbackAllowlist::default(),
            allowed_upload_roots: Vec::new(),
            dns_resolver: mock_resolver(vec![(
                "example.com",
                vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
            )]),
        });

        let nav_err = client
            .execute(&json!({
                "action": "navigate",
                "url": "https://example.com/",
                "host": "studio-mac"
            }))
            .await
            .unwrap_err();
        assert!(matches!(nav_err, HubError::Config(_)), "{nav_err:?}");
        assert!(nav_err.to_string().contains("not supported"));

        let snap_err = client
            .execute(&json!({
                "action": "snapshot",
                "host": "air"
            }))
            .await
            .unwrap_err();
        assert!(matches!(snap_err, HubError::Config(_)), "{snap_err:?}");

        let bad_type_err = client
            .execute(&json!({
                "action": "snapshot",
                "host": 123
            }))
            .await
            .unwrap_err();
        assert!(matches!(bad_type_err, HubError::Config(_)), "{bad_type_err:?}");
    }
}
