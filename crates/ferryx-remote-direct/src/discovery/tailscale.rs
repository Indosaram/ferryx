//! Tailscale-based peer discovery.
//!
//! Discovers Ferryx hosts reachable over the Tailnet by inspecting the
//! output of `tailscale status --json`. Each peer with a `100.x.y.z`
//! Tailscale IPv4 address becomes a [`TailscaleSshPeer`].

use parking_lot::RwLock;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Default TCP port Ferryx listens on.
pub const DEFAULT_FERRYX_PORT: u16 = 43821;

/// Subset of the `tailscale status --json` schema that we care about.
#[derive(Debug, Deserialize)]
struct TailscaleStatus {
    #[serde(rename = "Self", default)]
    myself: Option<TailscalePeer>,
    #[serde(rename = "Peer", default)]
    peer: HashMap<String, TailscalePeer>,
    #[serde(rename = "BackendState", default)]
    backend_state: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TailscalePeer {
    #[serde(rename = "ID", default)]
    id: Option<String>,
    #[serde(rename = "HostName", default)]
    host_name: Option<String>,
    #[serde(rename = "DNSName", default)]
    dns_name: Option<String>,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<String>,
    #[serde(rename = "Online", default)]
    online: bool,
    #[serde(rename = "OS", default)]
    os: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleSshPeer {
    pub node_id: String,
    pub hostname: String,
    pub dns_name: Option<String>,
    pub ipv4: String,
    pub online: bool,
    pub os: Option<String>,
}

/// One discovery pass: the peers we may configure, plus this node's own tailnet address.
///
/// The self address is reported separately because it never appears in `Peer`; a saved row that
/// names it describes the machine we are running on, not a remote host, so pruning must not treat
/// it as a vanished peer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TailscaleSshStatus {
    pub peers: Vec<TailscaleSshPeer>,
    pub self_ipv4: Option<String>,
}

#[derive(Debug)]
pub enum TailscaleDiscoveryError {
    Timeout,
    Command(String),
    Parse(String),
}

impl std::fmt::Display for TailscaleDiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "tailscale status command timed out"),
            Self::Command(message) | Self::Parse(message) => f.write_str(message),
        }
    }
}

/// Discovers Ferryx-capable peers on the Tailnet via the `tailscale` CLI.
#[derive(Debug, Default, Clone, Copy)]
pub struct TailscaleDiscoveryProvider;

impl TailscaleDiscoveryProvider {
    pub fn new() -> Self {
        Self
    }

    pub fn parse_ssh_status(json_str: &str) -> Result<TailscaleSshStatus, String> {
        let status: TailscaleStatus = serde_json::from_str(json_str)
            .map_err(|e| format!("invalid tailscale status json: {e}"))?;
        if status
            .backend_state
            .as_deref()
            .is_some_and(|state| state != "Running")
        {
            return Err(format!(
                "tailscale backend is not running: {}",
                status.backend_state.as_deref().unwrap_or("unknown")
            ));
        }
        let self_ipv4 = status
            .myself
            .as_ref()
            .and_then(|myself| tailnet_ipv4(&myself.tailscale_ips));
        let peers = status
            .peer
            .into_iter()
            .filter_map(|(key, peer)| {
                let ipv4 = tailnet_ipv4(&peer.tailscale_ips)?;
                let node_id = peer.id.filter(|id| !id.is_empty()).unwrap_or(key);
                let hostname = peer
                    .host_name
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| node_id.clone());
                let dns_name = peer
                    .dns_name
                    .map(|name| name.trim_end_matches('.').to_owned())
                    .filter(|name| !name.is_empty());
                let online = peer.online;
                Some(TailscaleSshPeer {
                    node_id,
                    hostname,
                    dns_name,
                    ipv4,
                    online,
                    os: peer.os,
                })
            })
            .collect();
        Ok(TailscaleSshStatus { peers, self_ipv4 })
    }

    pub fn parse_ssh_peers(json_str: &str) -> Result<Vec<TailscaleSshPeer>, String> {
        Ok(Self::parse_ssh_status(json_str)?.peers)
    }

    pub fn discover_ssh_peers(&self) -> Result<Vec<TailscaleSshPeer>, String> {
        let output = ferryx_foundation::util::no_window_command(tailscale_executable())
            .args(["status", "--json"])
            .output()
            .map_err(|e| format!("failed to run tailscale status: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "tailscale status exited with error: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Self::parse_ssh_peers(&String::from_utf8_lossy(&output.stdout))
    }

    pub async fn discover_ssh_status_async(
        &self,
    ) -> Result<TailscaleSshStatus, TailscaleDiscoveryError> {
        let executable = ferryx_foundation::blocking::run_blocking(|| Ok(tailscale_executable()))
            .await
            .map_err(|error| TailscaleDiscoveryError::Command(error.to_string()))?;
        let result = tokio::time::timeout(std::time::Duration::from_secs(6), async move {
            let output = ferryx_foundation::util::no_window_tokio_command(executable)
                .args(["status", "--json"])
                .kill_on_drop(true)
                .output()
                .await
                .map_err(|e| {
                    TailscaleDiscoveryError::Command(format!("failed to run tailscale status: {e}"))
                })?;
            if !output.status.success() {
                return Err(TailscaleDiscoveryError::Command(format!(
                    "tailscale status exited with error: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
            Self::parse_ssh_status(&String::from_utf8_lossy(&output.stdout))
                .map_err(TailscaleDiscoveryError::Parse)
        })
        .await;
        result.map_err(|_| TailscaleDiscoveryError::Timeout)?
    }

    pub async fn discover_ssh_peers_async(
        &self,
    ) -> Result<Vec<TailscaleSshPeer>, TailscaleDiscoveryError> {
        Ok(self.discover_ssh_status_async().await?.peers)
    }
}

fn tailnet_ipv4(values: &[String]) -> Option<String> {
    values.iter().find_map(|value| {
        let ip = value.parse::<Ipv4Addr>().ok()?;
        let [a, b, _, _] = ip.octets();
        (a == 100 && (64..=127).contains(&b)).then(|| ip.to_string())
    })
}

/// Timeout enforced on `tailscale whois --json`.
pub const WHOIS_TIMEOUT: Duration = Duration::from_secs(2);

/// Cache TTL for verified inbound Tailscale peer metadata.
pub const WHOIS_CACHE_TTL: Duration = Duration::from_secs(30);

const MAX_WHOIS_CACHE_ENTRIES: usize = 1024;

/// Verified identity of an inbound Tailscale peer from `tailscale whois --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleWhoisPeer {
    pub node_id: String,
    pub dns_name: String,
    pub tailscale_ips: Vec<IpAddr>,
    pub login_name: Option<String>,
    pub relayed: bool,
}

/// Errors produced when verifying an inbound Tailscale peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailscaleVerifyError {
    NotTailnetIp(IpAddr),
    RelayedPeerRejected { node_id: String, dns_name: String },
    Timeout,
    Command(String),
    Parse(String),
}

impl std::fmt::Display for TailscaleVerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotTailnetIp(ip) => {
                write!(f, "peer IP {ip} is not in Tailscale CGNAT/ULA ranges")
            }
            Self::RelayedPeerRejected { node_id, dns_name } => write!(
                f,
                "relayed Tailscale peer rejected under direct-tailnet policy ({dns_name} / {node_id})"
            ),
            Self::Timeout => write!(f, "tailscale whois command timed out"),
            Self::Command(msg) | Self::Parse(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for TailscaleVerifyError {}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// Returns `true` for Tailscale CGNAT IPv4 (`100.64.0.0/10`), IPv4-mapped IPv6
/// representations thereof (`::ffff:100.64.0.0/106`), or ULA IPv6 (`fd7a:115c:a1e0::/48`).
pub fn is_tailnet_ip(ip: IpAddr) -> bool {
    match normalize_ip(ip) {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 100 && (64..=127).contains(&b)
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            seg[0] == 0xfd7a && seg[1] == 0x115c && seg[2] == 0xa1e0
        }
    }
}

#[derive(Debug, Deserialize)]
struct TailscaleWhoisJson {
    #[serde(rename = "Node")]
    node: Option<TailscaleWhoisNode>,
    #[serde(rename = "UserProfile")]
    user_profile: Option<TailscaleWhoisUserProfile>,
    /// Optional peer status cross-check fields when present in enriched payloads.
    #[serde(rename = "CurAddr", default)]
    cur_addr: Option<String>,
    #[serde(rename = "Relayed", default)]
    relayed: Option<bool>,
    #[serde(rename = "Relay", default)]
    relay: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TailscaleWhoisNode {
    #[serde(rename = "ID", default)]
    id: Option<serde_json::Value>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "ComputedName", default)]
    computed_name: Option<String>,
    #[serde(rename = "Addresses", default)]
    addresses: Vec<String>,
    #[serde(rename = "DERP", default)]
    derp: Option<String>,
    #[serde(rename = "CurAddr", default)]
    cur_addr: Option<String>,
    #[serde(rename = "Relayed", default)]
    relayed: Option<bool>,
    #[serde(rename = "Relay", default)]
    relay: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TailscaleWhoisUserProfile {
    #[serde(rename = "LoginName", default)]
    login_name: Option<String>,
}

/// Parse the JSON output of `tailscale whois --json`.
///
/// Accepts both numeric (`123456`) and string (`"nAbCd"`) `Node.ID` encodings,
/// strips optional CIDR prefixes from `Node.Addresses` (e.g. `100.64.0.2/32`),
/// trims trailing dots from `Node.Name`, and determines `relayed` status from
/// explicit `Relayed`, `CurAddr` (non-empty means direct; explicitly empty with
/// a relay indicator means relayed), or active `Relay` (avoiding false positives
/// from home `Node.DERP` when `Relayed` and `CurAddr` are absent).
pub fn parse_tailscale_whois_json(raw: &str) -> Result<TailscaleWhoisPeer, TailscaleVerifyError> {
    let whois: TailscaleWhoisJson = serde_json::from_str(raw)
        .map_err(|e| TailscaleVerifyError::Parse(format!("invalid tailscale whois json: {e}")))?;

    let node = whois
        .node
        .ok_or_else(|| TailscaleVerifyError::Parse("tailscale whois json missing Node".into()))?;

    let node_id = match node.id {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => {
            return Err(TailscaleVerifyError::Parse(
                "tailscale whois json missing Node.ID".into(),
            ));
        }
    };

    let dns_name = node
        .name
        .as_deref()
        .or(node.computed_name.as_deref())
        .map(|s| s.trim().trim_end_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            TailscaleVerifyError::Parse("tailscale whois json missing Node.Name".into())
        })?;

    let mut tailscale_ips = Vec::with_capacity(node.addresses.len());
    for entry in &node.addresses {
        let ip_part = entry.split('/').next().unwrap_or("").trim();
        if let Ok(ip) = ip_part.parse::<IpAddr>() {
            if is_tailnet_ip(ip) {
                tailscale_ips.push(ip);
            }
        }
    }
    if tailscale_ips.is_empty() {
        return Err(TailscaleVerifyError::Parse(
            "tailscale whois json contains no tailnet IP addresses".into(),
        ));
    }

    let login_name = whois
        .user_profile
        .and_then(|u| u.login_name)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let explicit_relayed = whois.relayed.or(node.relayed);
    let cur_addr = whois.cur_addr.as_deref().or(node.cur_addr.as_deref());
    let active_relay = whois
        .relay
        .as_deref()
        .or(node.relay.as_deref())
        .is_some_and(|r| !r.trim().is_empty());
    let has_home_derp = node.derp.as_deref().is_some_and(|d| !d.trim().is_empty());
    let relayed = match (explicit_relayed, cur_addr) {
        (Some(flag), _) => flag,
        (None, Some(addr)) if !addr.trim().is_empty() => false,
        (None, Some(_)) => active_relay || has_home_derp,
        (None, None) => active_relay,
    };

    Ok(TailscaleWhoisPeer {
        node_id,
        dns_name,
        tailscale_ips,
        login_name,
        relayed,
    })
}

struct CachedWhoisPeer {
    peer: TailscaleWhoisPeer,
    cached_at: Instant,
}

fn whois_cache() -> &'static RwLock<HashMap<IpAddr, CachedWhoisPeer>> {
    static CACHE: OnceLock<RwLock<HashMap<IpAddr, CachedWhoisPeer>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn cache_get(ip: IpAddr, now: Instant) -> Option<TailscaleWhoisPeer> {
    let guard = whois_cache().read();
    let entry = guard.get(&ip)?;
    if now.saturating_duration_since(entry.cached_at) < WHOIS_CACHE_TTL {
        Some(entry.peer.clone())
    } else {
        None
    }
}

fn cache_insert(ip: IpAddr, peer: TailscaleWhoisPeer, now: Instant) {
    let mut guard = whois_cache().write();
    if guard.len() >= MAX_WHOIS_CACHE_ENTRIES {
        guard.retain(|_, entry| now.saturating_duration_since(entry.cached_at) < WHOIS_CACHE_TTL);
        if guard.len() >= MAX_WHOIS_CACHE_ENTRIES {
            guard.clear();
        }
    }
    guard.insert(
        ip,
        CachedWhoisPeer {
            peer,
            cached_at: now,
        },
    );
}

#[cfg(any(test, feature = "test-support"))]
pub fn clear_whois_cache_for_test() {
    whois_cache().write().clear();
}

#[cfg(any(test, feature = "test-support"))]
pub fn seed_whois_cache_for_test(ip: IpAddr, peer: TailscaleWhoisPeer, age: Duration) {
    let cached_at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
    whois_cache()
        .write()
        .insert(ip, CachedWhoisPeer { peer, cached_at });
}

fn enforce_direct_policy(
    peer: TailscaleWhoisPeer,
    require_direct: bool,
) -> Result<TailscaleWhoisPeer, TailscaleVerifyError> {
    if require_direct && peer.relayed {
        return Err(TailscaleVerifyError::RelayedPeerRejected {
            node_id: peer.node_id,
            dns_name: peer.dns_name,
        });
    }
    Ok(peer)
}

/// Verify an inbound Tailscale peer via `tailscale whois --json`.
///
/// - Rejects any `peer_addr` outside `100.64.0.0/10` or `fd7a:115c:a1e0::/48`.
/// - Caches verified metadata for [`WHOIS_CACHE_TTL`] (30s) in a `parking_lot::RwLock`.
/// - Invokes `tailscale whois --json <peer_addr>` strictly as argv (no shell) via
///   [`ferryx_foundation::util::no_window_tokio_command`] with `kill_on_drop(true)` and a 2s timeout.
/// - Rejects relayed peers when `require_direct` is `true`.
pub async fn verify_tailscale_peer(
    peer_addr: SocketAddr,
    require_direct: bool,
) -> Result<TailscaleWhoisPeer, TailscaleVerifyError> {
    let ip = normalize_ip(peer_addr.ip());
    if !is_tailnet_ip(ip) {
        return Err(TailscaleVerifyError::NotTailnetIp(ip));
    }

    if let Some(cached) = cache_get(ip, Instant::now()) {
        return enforce_direct_policy(cached, require_direct);
    }

    let executable = ferryx_foundation::blocking::run_blocking(|| Ok(tailscale_executable()))
        .await
        .map_err(|e| TailscaleVerifyError::Command(e.to_string()))?;

    let peer_arg = SocketAddr::new(ip, peer_addr.port()).to_string();
    let result = tokio::time::timeout(WHOIS_TIMEOUT, async move {
        let output = ferryx_foundation::util::no_window_tokio_command(executable)
            .args(["whois", "--json", &peer_arg])
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| {
                TailscaleVerifyError::Command(format!("failed to run tailscale whois: {e}"))
            })?;
        if !output.status.success() {
            return Err(TailscaleVerifyError::Command(format!(
                "tailscale whois exited with error: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        parse_tailscale_whois_json(&String::from_utf8_lossy(&output.stdout))
    })
    .await;

    let peer = result.map_err(|_| TailscaleVerifyError::Timeout)??;
    cache_insert(ip, peer.clone(), Instant::now());
    enforce_direct_policy(peer, require_direct)
}

fn tailscale_executable() -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    {
        for candidate in [
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
            "/usr/local/bin/tailscale",
            "/opt/homebrew/bin/tailscale",
        ] {
            let candidate = std::path::PathBuf::from(candidate);
            if candidate.is_file() {
                return candidate;
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let bundled = dir.join("../Resources/tailscale");
                if bundled.is_file() {
                    return bundled;
                }
            }
        }
    }
    std::path::PathBuf::from("tailscale")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_STATUS_JSON: &str = r#"
    {
        "Self": {
            "ID": "self-node",
            "HostName": "my-laptop",
            "DNSName": "my-laptop.tailnet-1234.ts.net.",
            "TailscaleIPs": ["100.64.0.1"],
            "Online": true
        },
        "Peer": {
            "peer1key": {
                "ID": "peer-1",
                "HostName": "mac-mini",
                "DNSName": "mac-mini.tailnet-1234.ts.net.",
                "TailscaleIPs": ["100.64.0.2", "fd7a:115c:a1e0::1"],
                "Online": true
            },
            "peer2key": {
                "ID": "peer-2",
                "HostName": "workstation",
                "DNSName": "workstation.tailnet-1234.ts.net.",
                "TailscaleIPs": ["100.64.0.3"],
                "Online": false
            }
        }
    }
    "#;

    #[test]
    fn test_tailscale_peer_discovery() {
        let peers = TailscaleDiscoveryProvider::parse_ssh_peers(SAMPLE_STATUS_JSON)
            .expect("should parse sample tailscale status json");

        assert_eq!(peers.len(), 2);

        let mac_mini = peers
            .iter()
            .find(|p| p.node_id == "peer-1")
            .expect("mac-mini peer present");
        assert_eq!(mac_mini.hostname, "mac-mini");
        assert_eq!(
            mac_mini.dns_name.as_deref(),
            Some("mac-mini.tailnet-1234.ts.net")
        );
        assert_eq!(mac_mini.ipv4, "100.64.0.2");
        assert!(mac_mini.online);

        let workstation = peers
            .iter()
            .find(|p| p.node_id == "peer-2")
            .expect("workstation peer present");
        assert_eq!(workstation.hostname, "workstation");
        assert_eq!(
            workstation.dns_name.as_deref(),
            Some("workstation.tailnet-1234.ts.net")
        );
        assert_eq!(workstation.ipv4, "100.64.0.3");
        assert!(!workstation.online);
    }

    #[test]
    fn test_parse_ssh_peers_invalid_input_errors() {
        let error = TailscaleDiscoveryProvider::parse_ssh_peers("not json")
            .expect_err("invalid json must be rejected");
        assert!(error.contains("invalid tailscale status json"));
    }

    #[test]
    fn test_parse_ssh_peers_skips_peers_without_ipv4() {
        let json = r#"
        {
            "Peer": {
                "peer1key": {
                    "ID": "peer-1",
                    "HostName": "ipv6-only",
                    "TailscaleIPs": ["fd7a:115c:a1e0::1"],
                    "Online": true
                }
            }
        }
        "#;
        let peers = TailscaleDiscoveryProvider::parse_ssh_peers(json).expect("should parse json");
        assert!(peers.is_empty());
    }

    #[test]
    fn ssh_peer_parser_rejects_invalid_cgnat() {
        let json = r#"{"Peer":{"n1":{"ID":"node-1","HostName":"box","TailscaleIPs":["100.200.0.1","100.64.0.8"],"Online":true,"BackendState":"Stopped","OS":"linux"},"n2":{"ID":"node-2","HostName":"bad","TailscaleIPs":["100.200.0.1"],"Online":true}}}"#;
        let peers = TailscaleDiscoveryProvider::parse_ssh_peers(json).expect("fixture parse");
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].ipv4, "100.64.0.8");
        assert!(peers[0].online);
        assert_eq!(peers[0].os.as_deref(), Some("linux"));
    }

    #[test]
    fn stopped_local_backend_is_a_discovery_error() {
        let json = r#"{"BackendState":"Stopped","Peer":{}}"#;
        assert!(TailscaleDiscoveryProvider::parse_ssh_peers(json)
            .unwrap_err()
            .contains("not running"));
    }

    #[test]
    fn parses_direct_tailscale_whois_json() {
        let raw = r#"{
            "Node": {
                "ID": 987654321,
                "Name": "macbook.tailnet-1234.ts.net.",
                "Addresses": ["100.64.0.10/32", "fd7a:115c:a1e0::10/128"],
                "DERP": ""
            },
            "UserProfile": {
                "LoginName": "alice@example.com"
            }
        }"#;
        let peer = parse_tailscale_whois_json(raw).expect("valid direct whois json");
        assert_eq!(peer.node_id, "987654321");
        assert_eq!(peer.dns_name, "macbook.tailnet-1234.ts.net");
        assert_eq!(peer.tailscale_ips.len(), 2);
        assert_eq!(peer.login_name.as_deref(), Some("alice@example.com"));
        assert!(!peer.relayed);
    }

    #[test]
    fn parses_relayed_and_cur_addr_override_whois_json() {
        // Home Node.DERP alone (with Relayed, CurAddr, and Relay absent) must NOT be treated as relayed
        let home_derp_only_raw = r#"{
            "Node": {
                "ID": "nAbCd123",
                "Name": "iphone.tailnet.ts.net.",
                "Addresses": ["100.100.1.5/32"],
                "DERP": "127.3.3.40:1"
            }
        }"#;
        let home_derp_only =
            parse_tailscale_whois_json(home_derp_only_raw).expect("valid direct home-DERP json");
        assert_eq!(home_derp_only.node_id, "nAbCd123");
        assert!(!home_derp_only.relayed);
        assert!(home_derp_only.login_name.is_none());

        // Explicitly empty CurAddr with Node.DERP indicates relayed connection
        let empty_cur_addr_raw = r#"{
            "Node": {
                "ID": "nAbCd123",
                "Name": "iphone.tailnet.ts.net.",
                "Addresses": ["100.100.1.5/32"],
                "DERP": "127.3.3.40:1"
            },
            "CurAddr": ""
        }"#;
        let empty_cur_addr =
            parse_tailscale_whois_json(empty_cur_addr_raw).expect("valid relayed whois json");
        assert!(empty_cur_addr.relayed);

        // Explicit Relayed: true
        let explicit_relayed_raw = r#"{
            "Node": {
                "ID": "nAbCd123",
                "Name": "iphone.tailnet.ts.net.",
                "Addresses": ["100.100.1.5/32"]
            },
            "Relayed": true
        }"#;
        assert!(
            parse_tailscale_whois_json(explicit_relayed_raw)
                .expect("valid explicit relayed json")
                .relayed
        );

        // Active Relay field without CurAddr
        let active_relay_raw = r#"{
            "Node": {
                "ID": "nAbCd123",
                "Name": "iphone.tailnet.ts.net.",
                "Addresses": ["100.100.1.5/32"]
            },
            "Relay": "nyc"
        }"#;
        assert!(
            parse_tailscale_whois_json(active_relay_raw)
                .expect("valid active relay json")
                .relayed
        );

        // Non-empty CurAddr indicates direct even when DERP / Relay are present
        let direct_override = r#"{
            "Node": {
                "ID": "nAbCd123",
                "Name": "iphone.tailnet.ts.net.",
                "Addresses": ["100.100.1.5/32"],
                "DERP": "127.3.3.40:1"
            },
            "Relay": "nyc",
            "CurAddr": "192.168.1.25:41641"
        }"#;
        let direct = parse_tailscale_whois_json(direct_override).expect("valid direct override");
        assert!(!direct.relayed);
    }

    #[test]
    fn rejects_malformed_whois_json() {
        assert!(matches!(
            parse_tailscale_whois_json("not json"),
            Err(TailscaleVerifyError::Parse(_))
        ));
        assert!(matches!(
            parse_tailscale_whois_json(r#"{}"#),
            Err(TailscaleVerifyError::Parse(_))
        ));
        assert!(matches!(
            parse_tailscale_whois_json(
                r#"{"Node":{"ID":"n1","Name":"box.ts.net.","Addresses":["192.168.1.1/32"]}}"#
            ),
            Err(TailscaleVerifyError::Parse(_))
        ));
        assert!(matches!(
            parse_tailscale_whois_json(
                r#"{"Node":{"Name":"box.ts.net.","Addresses":["100.64.0.2/32"]}}"#
            ),
            Err(TailscaleVerifyError::Parse(_))
        ));
    }

    #[test]
    fn validates_tailnet_cgnat_and_ula_ranges() {
        assert!(is_tailnet_ip("100.64.0.0".parse().unwrap()));
        assert!(is_tailnet_ip("100.127.255.255".parse().unwrap()));
        assert!(is_tailnet_ip("fd7a:115c:a1e0::1".parse().unwrap()));
        assert!(is_tailnet_ip("::ffff:100.64.0.1".parse().unwrap()));
        assert!(!is_tailnet_ip("100.63.255.255".parse().unwrap()));
        assert!(!is_tailnet_ip("100.128.0.0".parse().unwrap()));
        assert!(!is_tailnet_ip("192.168.1.10".parse().unwrap()));
        assert!(!is_tailnet_ip("::ffff:192.168.1.1".parse().unwrap()));
        assert!(!is_tailnet_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_tailnet_ip("fe80::1".parse().unwrap()));
    }

    #[tokio::test]
    async fn verify_tailscale_peer_rejects_non_tailnet_ip() {
        let addr: SocketAddr = "192.168.1.20:43821".parse().unwrap();
        let err = verify_tailscale_peer(addr, true)
            .await
            .expect_err("non-tailnet IP must be rejected");
        assert_eq!(err, TailscaleVerifyError::NotTailnetIp(addr.ip()));
    }

    #[tokio::test]
    async fn verify_tailscale_peer_uses_cache_and_enforces_require_direct() {
        clear_whois_cache_for_test();
        let ip: IpAddr = "100.64.99.42".parse().unwrap();
        let addr = SocketAddr::new(ip, 43821);
        let peer = TailscaleWhoisPeer {
            node_id: "n-relayed-1".into(),
            dns_name: "phone.tailnet.ts.net".into(),
            tailscale_ips: vec![ip],
            login_name: Some("alice@example.com".into()),
            relayed: true,
        };
        seed_whois_cache_for_test(ip, peer.clone(), Duration::from_secs(1));

        // Relayed peer allowed when require_direct is false
        let allowed = verify_tailscale_peer(addr, false)
            .await
            .expect("relayed allowed when require_direct=false");
        assert_eq!(allowed, peer);

        // Relayed peer rejected when require_direct is true
        let err = verify_tailscale_peer(addr, true)
            .await
            .expect_err("relayed must be rejected when require_direct=true");
        assert_eq!(
            err,
            TailscaleVerifyError::RelayedPeerRejected {
                node_id: "n-relayed-1".into(),
                dns_name: "phone.tailnet.ts.net".into(),
            }
        );

        // IPv4-mapped IPv6 socket address must normalize to the same cache key and enforce require_direct
        let mapped_addr: SocketAddr = "[::ffff:100.64.99.42]:43821".parse().unwrap();
        let mapped_err = verify_tailscale_peer(mapped_addr, true)
            .await
            .expect_err("IPv4-mapped relayed peer must be rejected when require_direct=true");
        assert_eq!(
            mapped_err,
            TailscaleVerifyError::RelayedPeerRejected {
                node_id: "n-relayed-1".into(),
                dns_name: "phone.tailnet.ts.net".into(),
            }
        );

        // Expired cache entry must not be served as fresh
        assert!(cache_get(ip, Instant::now() + WHOIS_CACHE_TTL).is_none());
        clear_whois_cache_for_test();
    }
}
