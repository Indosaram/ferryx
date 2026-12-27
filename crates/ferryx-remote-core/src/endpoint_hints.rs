//! Pure IP range classification helpers for direct endpoint hints and host address sampling.

use std::net::IpAddr;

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
