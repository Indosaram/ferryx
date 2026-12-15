//! The direct routes a host may publish to a paired client next to its relay URL.
//!
//! A published route is only a hint: the client still has to complete the Noise IK
//! handshake against the pinned machine attach key before it sends anything over it.
//! The list is therefore kept small and honest so it fits a pairing QR code and never
//! points a phone at an address the host could not have bound:
//!
//! - at most one tailnet origin (Tailscale CGNAT `100.64.0.0/10` or its `fd7a:115c:a1e0::/48` ULA),
//! - at most one multicast DNS origin (`<label>.local`),
//! - at most two RFC 1918 LAN origins.
//!
//! Unspecified (`0.0.0.0`, `::`), loopback, link-local, multicast, public and malformed
//! addresses are refused. The gateway itself never binds `0.0.0.0` for these routes; this
//! module only formats addresses that were classified elsewhere.

use std::net::{IpAddr, SocketAddr};

use serde::Serialize;

use super::local_hostname::{is_valid_label, MDNS_SUFFIX};
use crate::paired_host::inventory::{PublishedOrigin, PublishedOriginKind};

/// Upper bound on published LAN origins; a third adds QR bytes without a new network.
pub const MAX_LAN_HINTS: usize = 2;
/// Upper bound on published tailnet origins.
pub const MAX_TAILNET_HINTS: usize = 1;
/// Upper bound on published multicast DNS origins.
pub const MAX_MDNS_HINTS: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum EndpointHintKind {
    Tailnet,
    Mdns,
    Lan,
}

/// One publishable direct route, as an `http://host:port` origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointHint {
    pub kind: EndpointHintKind,
    pub origin: String,
}

/// Addresses the gateway actually bound, gathered by the caller.
#[derive(Debug, Clone, Default)]
pub struct EndpointHintSources<'a> {
    /// The direct gateway port. `0` publishes nothing.
    pub port: u16,
    /// Overlay addresses this host holds, in preference order.
    pub tailnet_addrs: &'a [IpAddr],
    /// This host's `<label>.local` name (see `local_hostname::local_mdns_host_name`).
    pub mdns_host: Option<&'a str>,
    /// LAN interface addresses, in preference order.
    pub lan_addrs: &'a [IpAddr],
}

/// What a host status payload carries for a pairing client: the relay URL that always
/// works, the pinned machine attach public key every direct route must prove, and the
/// optional direct routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedEndpointHints {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attach_public_key: Option<String>,
    pub origins: Vec<EndpointHint>,
}

impl PublishedEndpointHints {
    pub fn new(
        relay_url: Option<String>,
        attach_public_key: Option<String>,
        sources: &EndpointHintSources<'_>,
    ) -> Self {
        Self {
            relay_url,
            attach_public_key,
            origins: published_origins_for(sources),
        }
    }
}

/// The ordered, capped and validated route list: tailnet, then mDNS, then LAN.
pub fn published_origins_for(sources: &EndpointHintSources<'_>) -> Vec<EndpointHint> {
    if sources.port == 0 {
        return Vec::new();
    }
    let mut hints: Vec<EndpointHint> = Vec::new();
    let mut push = |kind: EndpointHintKind, origin: String, cap: usize| {
        let taken = hints.iter().filter(|hint| hint.kind == kind).count();
        if taken < cap && !hints.iter().any(|hint| hint.origin == origin) {
            hints.push(EndpointHint { kind, origin });
        }
    };
    for addr in sources
        .tailnet_addrs
        .iter()
        .copied()
        .filter(|addr| is_tailnet_ip(*addr))
    {
        let origin = ip_origin(addr, sources.port);
        push(EndpointHintKind::Tailnet, origin, MAX_TAILNET_HINTS);
    }
    if let Some(host) = sources.mdns_host.filter(|host| is_mdns_host(host)) {
        let origin = format!("http://{host}:{}", sources.port);
        push(EndpointHintKind::Mdns, origin, MAX_MDNS_HINTS);
    }
    for addr in sources
        .lan_addrs
        .iter()
        .copied()
        .filter(|addr| is_rfc1918_ip(*addr))
    {
        let origin = ip_origin(addr, sources.port);
        push(EndpointHintKind::Lan, origin, MAX_LAN_HINTS);
    }
    hints
}

/// Classifies an advertised `http://host:port` origin, refusing anything this module would
/// not have published itself (paths, credentials, queries, unsafe or public addresses).
pub fn classify_origin(origin: &str) -> Option<EndpointHintKind> {
    let authority = origin.strip_prefix("http://")?;
    if authority.is_empty() || authority.contains(['/', '?', '#', '@']) {
        return None;
    }
    if let Ok(socket) = authority.parse::<SocketAddr>() {
        if socket.port() == 0 {
            return None;
        }
        let ip = socket.ip();
        return if is_tailnet_ip(ip) {
            Some(EndpointHintKind::Tailnet)
        } else if is_rfc1918_ip(ip) {
            Some(EndpointHintKind::Lan)
        } else {
            None
        };
    }
    let (host, port) = authority.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    (port != 0 && is_mdns_host(host)).then_some(EndpointHintKind::Mdns)
}

/// Maps hints onto the inventory record shape. The inventory has no mDNS kind, so a
/// `.local` route is recorded as a generic direct origin.
pub fn to_published_origins(hints: &[EndpointHint], observed_at: u64) -> Vec<PublishedOrigin> {
    hints
        .iter()
        .map(|hint| PublishedOrigin {
            kind: match hint.kind {
                EndpointHintKind::Tailnet => PublishedOriginKind::Tailscale,
                EndpointHintKind::Lan => PublishedOriginKind::Lan,
                EndpointHintKind::Mdns => PublishedOriginKind::Direct,
            },
            origin: hint.origin.clone(),
            observed_at,
        })
        .collect()
}

fn ip_origin(ip: IpAddr, port: u16) -> String {
    format!("http://{}", SocketAddr::new(ip, port))
}

fn is_mdns_host(host: &str) -> bool {
    host.strip_suffix(MDNS_SUFFIX).is_some_and(is_valid_label)
}

/// True for Tailscale's CGNAT range and its IPv6 ULA prefix.
pub fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 100 && (64..=127).contains(&b)
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0
        }
    }
}

/// True only for the three RFC 1918 private IPv4 blocks (`10/8`, `172.16/12`, `192.168/16`).
/// Unspecified, loopback, link-local and every IPv6 address are outside them.
pub fn is_rfc1918_ip(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.is_private())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("ip literal")
    }

    fn hint(kind: EndpointHintKind, origin: &str) -> EndpointHint {
        EndpointHint {
            kind,
            origin: origin.to_owned(),
        }
    }

    #[test]
    fn caps_each_kind_and_orders_tailnet_mdns_lan() {
        let tailnet = [ip("100.101.102.103"), ip("100.64.0.9")];
        let lan = [ip("192.168.1.20"), ip("10.0.0.5"), ip("172.16.4.4")];
        let hints = published_origins_for(&EndpointHintSources {
            port: 43821,
            tailnet_addrs: &tailnet,
            mdns_host: Some("maho-mac.local"),
            lan_addrs: &lan,
        });
        assert_eq!(
            hints,
            vec![
                hint(EndpointHintKind::Tailnet, "http://100.101.102.103:43821"),
                hint(EndpointHintKind::Mdns, "http://maho-mac.local:43821"),
                hint(EndpointHintKind::Lan, "http://192.168.1.20:43821"),
                hint(EndpointHintKind::Lan, "http://10.0.0.5:43821"),
            ]
        );
    }

    #[test]
    fn rejects_unspecified_loopback_link_local_and_public_addresses() {
        let lan = [
            ip("0.0.0.0"),
            ip("127.0.0.1"),
            ip("169.254.10.1"),
            ip("8.8.8.8"),
            ip("::"),
            ip("::1"),
            ip("fe80::1"),
            ip("::ffff:192.168.1.1"),
            ip("224.0.0.251"),
            ip("100.64.0.1"),
            ip("172.32.0.1"),
            ip("192.168.7.7"),
        ];
        let tailnet = [
            ip("0.0.0.0"),
            ip("127.0.0.1"),
            ip("100.128.0.1"),
            ip("10.0.0.1"),
        ];
        let hints = published_origins_for(&EndpointHintSources {
            port: 43821,
            tailnet_addrs: &tailnet,
            mdns_host: Some("localhost.local"),
            lan_addrs: &lan,
        });
        assert_eq!(
            hints,
            vec![hint(EndpointHintKind::Lan, "http://192.168.7.7:43821")]
        );
    }

    #[test]
    fn deduplicates_repeated_addresses_and_publishes_nothing_without_a_port() {
        let lan = [ip("192.168.1.20"), ip("192.168.1.20"), ip("10.1.1.1")];
        let sources = EndpointHintSources {
            port: 43821,
            lan_addrs: &lan,
            ..Default::default()
        };
        assert_eq!(published_origins_for(&sources).len(), 2);
        assert!(published_origins_for(&EndpointHintSources { port: 0, ..sources }).is_empty());
    }

    #[test]
    fn formats_tailnet_ipv6_with_brackets() {
        let tailnet = [ip("fd7a:115c:a1e0::1")];
        let hints = published_origins_for(&EndpointHintSources {
            port: 43821,
            tailnet_addrs: &tailnet,
            ..Default::default()
        });
        assert_eq!(hints[0].origin, "http://[fd7a:115c:a1e0::1]:43821");
        assert_eq!(
            classify_origin(&hints[0].origin),
            Some(EndpointHintKind::Tailnet)
        );
    }

    #[test]
    fn classifies_only_origins_this_module_could_publish() {
        let lan = classify_origin("http://192.168.1.20:43821");
        assert_eq!(lan, Some(EndpointHintKind::Lan));
        let tailnet = classify_origin("http://100.70.1.2:43821");
        assert_eq!(tailnet, Some(EndpointHintKind::Tailnet));
        let mdns = classify_origin("http://maho-mac.local:43821");
        assert_eq!(mdns, Some(EndpointHintKind::Mdns));
        for origin in [
            "http://0.0.0.0:43821",
            "http://127.0.0.1:43821",
            "http://169.254.1.1:43821",
            "http://8.8.8.8:43821",
            "https://192.168.1.20:43821",
            "http://192.168.1.20",
            "http://192.168.1.20:0",
            "http://192.168.1.20:43821/pair",
            "http://user@192.168.1.20:43821",
            "http://evil.example:43821",
            "http://Maho-Mac.local:43821",
            "http://a.b.local:43821",
            "http://[::1]:43821",
            "http://[fe80::1]:43821",
            "",
            "http://",
        ] {
            assert_eq!(classify_origin(origin), None, "{origin}");
        }
    }

    #[test]
    fn maps_hints_onto_inventory_records() {
        let hints = vec![
            hint(EndpointHintKind::Tailnet, "http://100.70.1.2:1"),
            hint(EndpointHintKind::Mdns, "http://m.local:1"),
            hint(EndpointHintKind::Lan, "http://10.0.0.2:1"),
        ];
        let kinds: Vec<_> = to_published_origins(&hints, 7)
            .into_iter()
            .map(|origin| (origin.kind, origin.observed_at))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (PublishedOriginKind::Tailscale, 7),
                (PublishedOriginKind::Direct, 7),
                (PublishedOriginKind::Lan, 7),
            ]
        );
    }

    #[test]
    fn status_payload_carries_relay_and_pinned_attach_key() {
        let lan = [ip("192.168.1.20")];
        let sources = EndpointHintSources {
            port: 43821,
            lan_addrs: &lan,
            ..Default::default()
        };
        let payload = PublishedEndpointHints::new(
            Some("wss://relay.example.com".into()),
            Some("attach-public-key".into()),
            &sources,
        );
        let json = serde_json::to_value(&payload).expect("serialize");
        assert_eq!(json["relayUrl"], "wss://relay.example.com");
        assert_eq!(json["attachPublicKey"], "attach-public-key");
        assert_eq!(json["origins"][0]["kind"], "lan");
    }
}
