//! Addresses a direct media path can be offered on: this machine's interface addresses, and the
//! public (server-reflexive) address a STUN server sees for a UDP socket, which lets peers behind
//! different NATs reach each other once both sides have sent toward the other.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ferryx_rd_proto::MAX_DIRECT_PATH_CANDIDATES;

/// Unicast IPv4 addresses of this machine's up interfaces, most likely to be reachable first:
/// private LAN ranges, then CGNAT-range overlays (Tailscale and similar), then any other
/// address. Loopback, link-local, unspecified, broadcast and multicast addresses never qualify.
/// The list is capped at [`MAX_DIRECT_PATH_CANDIDATES`] and empty when interfaces cannot be read.
pub fn local_ipv4_candidates() -> Vec<Ipv4Addr> {
    rank_ipv4_candidates(up_interface_ipv4())
}

/// IPv4 addresses of the interfaces that are up and running. An interface that is down can keep
/// its address (macOS leaves it on the `utun` of a disconnected VPN), but it has no route of its
/// own: a datagram to that address leaves by the default route and is lost, so offering it only
/// spends a candidate slot and, ranked first, hides the addresses that work.
#[cfg(unix)]
fn up_interface_ipv4() -> Vec<Ipv4Addr> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: on success `head` owns a list that is freed once below and not used after that.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        let error = std::io::Error::last_os_error();
        tracing::debug!(%error, "cannot enumerate interfaces for a direct media path");
        return Vec::new();
    }
    let up = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_uint;
    let mut addresses = Vec::new();
    let mut entry = head;
    while !entry.is_null() {
        // SAFETY: `entry` is a node of the live list; an AF_INET `ifa_addr` is a `sockaddr_in`.
        let interface = unsafe { &*entry };
        let address = interface.ifa_addr;
        if interface.ifa_flags & up == up
            && !address.is_null()
            && i32::from(unsafe { (*address).sa_family }) == libc::AF_INET
        {
            let address = unsafe { &*address.cast::<libc::sockaddr_in>() };
            addresses.push(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)));
        }
        entry = interface.ifa_next;
    }
    // SAFETY: `head` came from the successful getifaddrs above.
    unsafe { libc::freeifaddrs(head) };
    addresses
}

/// IPv4 addresses of the interfaces Windows reports.
#[cfg(not(unix))]
fn up_interface_ipv4() -> Vec<Ipv4Addr> {
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => interfaces
            .into_iter()
            .filter_map(|interface| match interface.ip() {
                IpAddr::V4(ip) => Some(ip),
                IpAddr::V6(_) => None,
            })
            .collect(),
        Err(error) => {
            tracing::debug!(%error, "cannot enumerate interfaces for a direct media path");
            Vec::new()
        }
    }
}

/// Filters, orders and caps `addresses` as [`local_ipv4_candidates`] does.
pub fn rank_ipv4_candidates(addresses: impl IntoIterator<Item = Ipv4Addr>) -> Vec<Ipv4Addr> {
    let mut ranked: Vec<(u8, Ipv4Addr)> = addresses
        .into_iter()
        .filter(|ip| {
            !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
                && !ip.is_multicast()
                && !ip.is_documentation()
        })
        .map(|ip| (rank(ip), ip))
        .collect();
    ranked.sort();
    ranked.dedup_by_key(|(_, ip)| *ip);
    ranked
        .into_iter()
        .map(|(_, ip)| ip)
        .take(MAX_DIRECT_PATH_CANDIDATES)
        .collect()
}

/// Whether `ip` is in RFC 6598 CGNAT (`100.64.0.0/10`), used by overlay networks such as Tailscale.
pub fn is_cgnat_overlay(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 100 && (64..128).contains(&b)
        }
        IpAddr::V6(_) => false,
    }
}

fn rank(ip: Ipv4Addr) -> u8 {
    if ip.is_private() {
        0
    } else if is_cgnat_overlay(IpAddr::V4(ip)) {
        1
    } else {
        2
    }
}

/// Set to `reflexive` to offer only STUN-discovered public addresses, to check NAT traversal
/// between machines that could also reach each other on a shared network.
pub const CANDIDATES_ENV: &str = "FERRYX_RD_DIRECT_PATH_CANDIDATES";

/// Whether interface addresses are left out of offers (see [`CANDIDATES_ENV`]).
pub fn reflexive_only() -> bool {
    std::env::var(CANDIDATES_ENV).is_ok_and(|value| value.trim() == "reflexive")
}

/// Overrides the STUN servers (comma-separated `host:port`); an empty value turns reflexive
/// candidates off.
pub const STUN_SERVERS_ENV: &str = "FERRYX_RD_STUN_SERVERS";
/// The same public servers the paired-host direct path already uses.
const DEFAULT_STUN_SERVERS: [&str; 2] = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"];
/// How long resolved STUN server addresses are reused.
const STUN_RESOLVE_TTL: Duration = Duration::from_secs(600);
/// Maximum number of STUN server hostnames resolved concurrently.
const MAX_CONCURRENT_STUN_DNS: usize = 8;
/// Once at least one healthy IPv4 STUN server resolves, wait at most this long for
/// slower siblings so one blackholed DNS server never stalls startup.
const STUN_DNS_STRAGGLER_GRACE: Duration = Duration::from_millis(150);
/// Upper bound when every configured STUN server's DNS is unresponsive.
const STUN_DNS_TOTAL_TIMEOUT: Duration = Duration::from_secs(5);

/// The configured STUN server names.
pub fn stun_server_names() -> Vec<String> {
    match std::env::var(STUN_SERVERS_ENV) {
        Ok(value) => value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        Err(_) => DEFAULT_STUN_SERVERS.map(str::to_owned).to_vec(),
    }
}

fn resolve_single_ipv4(name: &str) -> Option<SocketAddr> {
    if let Ok(address) = name.parse::<SocketAddr>() {
        return address.is_ipv4().then_some(address);
    }
    match name.to_socket_addrs() {
        Ok(mut addresses) => addresses.find(SocketAddr::is_ipv4),
        Err(error) => {
            tracing::debug!(%name, %error, "STUN server does not resolve");
            None
        }
    }
}

fn resolve_stun_servers_with<F>(
    names: &[String],
    straggler_grace: Duration,
    total_timeout: Duration,
    resolver: F,
) -> Vec<SocketAddr>
where
    F: Fn(&str) -> Option<SocketAddr> + Send + Sync + 'static,
{
    if names.is_empty() {
        return Vec::new();
    }
    let capped = &names[..names.len().min(MAX_CONCURRENT_STUN_DNS)];
    if capped.len() == 1 {
        return resolver(&capped[0]).into_iter().collect();
    }
    let resolver = std::sync::Arc::new(resolver);
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Option<SocketAddr>)>();
    let mut spawned = 0usize;
    for (index, name) in capped.iter().enumerate() {
        let worker_tx = tx.clone();
        let worker_resolver = std::sync::Arc::clone(&resolver);
        let worker_name = name.clone();
        match std::thread::Builder::new()
            .name("ferryx-rd-stun-dns".into())
            .spawn(move || {
                let resolved = worker_resolver(&worker_name);
                let _ = worker_tx.send((index, resolved));
            }) {
            Ok(_) => spawned += 1,
            Err(error) => {
                tracing::debug!(%error, "failed to spawn STUN DNS worker; resolving inline");
                let _ = tx.send((index, resolver(name)));
                spawned += 1;
            }
        }
    }
    drop(tx);

    let mut by_index: Vec<Option<SocketAddr>> = vec![None; capped.len()];
    let mut received = 0usize;
    let mut found_any = false;
    let mut deadline = Instant::now() + total_timeout;

    while received < spawned {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        match rx.recv_timeout(remaining) {
            Ok((index, addr)) => {
                received += 1;
                if let Some(addr) = addr {
                    by_index[index] = Some(addr);
                    if !found_any {
                        found_any = true;
                        let grace_deadline = Instant::now() + straggler_grace;
                        if grace_deadline < deadline {
                            deadline = grace_deadline;
                        }
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let mut servers = Vec::with_capacity(capped.len());
    for addr in by_index.into_iter().flatten() {
        if !servers.contains(&addr) {
            servers.push(addr);
        }
    }
    servers
}

/// IPv4 addresses of `names`; names that do not resolve are skipped.
/// Resolves servers concurrently with bounded straggler wait once a healthy IPv4
/// address is available so a slow or blackholed DNS entry cannot stall startup.
pub fn resolve_stun_servers(names: &[String]) -> Vec<SocketAddr> {
    resolve_stun_servers_with(
        names,
        STUN_DNS_STRAGGLER_GRACE,
        STUN_DNS_TOTAL_TIMEOUT,
        resolve_single_ipv4,
    )
}

struct StunCache {
    resolved: Option<(Instant, Vec<SocketAddr>)>,
    resolving: bool,
}

static STUN_CACHE: Mutex<StunCache> = Mutex::new(StunCache {
    resolved: None,
    resolving: false,
});

/// The configured STUN servers without blocking: `None` until a background resolution (started
/// by the first call, and again once the result is [`STUN_RESOLVE_TTL`] old) has finished.
pub fn stun_servers_nonblocking() -> Option<Vec<SocketAddr>> {
    let mut cache = STUN_CACHE.lock().ok()?;
    let fresh = cache
        .resolved
        .as_ref()
        .is_some_and(|(at, _)| at.elapsed() < STUN_RESOLVE_TTL);
    if !fresh && !cache.resolving {
        cache.resolving = true;
        let spawned = std::thread::Builder::new()
            .name("ferryx-rd-stun-resolve".into())
            .spawn(|| {
                let servers = resolve_stun_servers(&stun_server_names());
                if let Ok(mut cache) = STUN_CACHE.lock() {
                    cache.resolved = Some((Instant::now(), servers));
                    cache.resolving = false;
                }
            });
        if spawned.is_err() {
            cache.resolving = false;
        }
    }
    cache.resolved.as_ref().map(|(_, servers)| servers.clone())
}

/// A fresh STUN transaction id.
pub fn stun_transaction_id() -> [u8; 12] {
    let mut id = [0_u8; 12];
    if openssl::rand::rand_bytes(&mut id).is_err() {
        // Only matching replies to requests depends on it; a clock-derived id still does that.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        id.copy_from_slice(&nanos.to_le_bytes()[..12]);
    }
    id
}

/// An RFC 5389 binding request for `transaction_id`.
pub fn stun_request(transaction_id: [u8; 12]) -> [u8; 20] {
    crate::stun::binding_request(transaction_id)
}

/// The mapped address in a binding response to `transaction_id`, if `data` is one.
pub fn stun_mapped_address(data: &[u8], transaction_id: [u8; 12]) -> Option<SocketAddr> {
    crate::stun::parse_binding_response(data, transaction_id).ok()
}

/// Asks every server in `servers` from `socket` (unconnected) and returns the first mapped
/// address, waiting at most `wait`. Other datagrams arriving meanwhile are discarded. Blocks.
pub fn query_reflexive(
    socket: &UdpSocket,
    servers: &[SocketAddr],
    wait: Duration,
) -> Option<SocketAddr> {
    if servers.is_empty() {
        return None;
    }
    let transaction_id = stun_transaction_id();
    let request = stun_request(transaction_id);
    for server in servers {
        let _ = socket.send_to(&request, server);
    }
    let previous = socket.read_timeout().ok().flatten();
    let deadline = Instant::now() + wait;
    let mut buffer = [0_u8; 1024];
    let mut mapped = None;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        if left.is_zero() || socket.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match socket.recv_from(&mut buffer) {
            Ok((length, from)) if servers.contains(&from) => {
                if let Some(address) = stun_mapped_address(&buffer[..length], transaction_id) {
                    mapped = Some(address);
                    break;
                }
            }
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break
            }
            // A Windows ICMP port-unreachable report from an earlier send; keep waiting.
            Err(_) => {}
        }
    }
    let _ = socket.set_read_timeout(previous);
    mapped
}

/// `local` (interface addresses with the socket's port) followed by `reflexive` when it adds a
/// usable address no local candidate already names, capped at [`MAX_DIRECT_PATH_CANDIDATES`].
pub fn with_reflexive(
    mut local: Vec<SocketAddr>,
    reflexive: Option<SocketAddr>,
) -> Vec<SocketAddr> {
    let Some(reflexive) = reflexive.filter(|address| {
        let IpAddr::V4(ip) = address.ip() else {
            return false;
        };
        address.port() != 0
            && !ip.is_loopback()
            && !ip.is_link_local()
            && !ip.is_unspecified()
            && !ip.is_broadcast()
            && !ip.is_multicast()
    }) else {
        local.truncate(MAX_DIRECT_PATH_CANDIDATES);
        return local;
    };
    if local.contains(&reflexive) {
        local.truncate(MAX_DIRECT_PATH_CANDIDATES);
        return local;
    }
    local.truncate(MAX_DIRECT_PATH_CANDIDATES - 1);
    local.push(reflexive);
    local
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgnat_overlay_is_exactly_100_64_slash_10() {
        for inside in ["100.64.0.0", "100.100.1.2", "100.127.255.255"] {
            assert!(is_cgnat_overlay(inside.parse().unwrap()), "{inside}");
        }
        for outside in [
            "100.63.255.255",
            "100.128.0.0",
            "10.0.0.1",
            "fd7a:115c:a1e0::1",
        ] {
            assert!(!is_cgnat_overlay(outside.parse().unwrap()), "{outside}");
        }
    }

    /// Answers each binding request with `mapped` (or the requester's own address).
    fn fake_stun(mapped: Option<SocketAddr>) -> SocketAddr {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 512];
            while let Ok((length, from)) = server.recv_from(&mut buffer) {
                if length < 20 {
                    continue;
                }
                let id: [u8; 12] = buffer[8..20].try_into().unwrap();
                let _ = server.send_to(&test_binding_response(id, mapped.unwrap_or(from)), from);
            }
        });
        address
    }

    pub(crate) fn test_binding_response(id: [u8; 12], mapped: SocketAddr) -> Vec<u8> {
        let SocketAddr::V4(mapped) = mapped else {
            panic!("IPv4 only")
        };
        let cookie = 0x2112_a442_u32;
        let mut response = vec![0x01, 0x01, 0, 12];
        response.extend_from_slice(&cookie.to_be_bytes());
        response.extend_from_slice(&id);
        response.extend_from_slice(&[0x00, 0x20, 0, 8, 0, 1]);
        response.extend_from_slice(&(mapped.port() ^ (cookie >> 16) as u16).to_be_bytes());
        response.extend_from_slice(&(u32::from(*mapped.ip()) ^ cookie).to_be_bytes());
        response
    }

    #[test]
    fn queries_the_reflexive_address_and_restores_the_timeout() {
        let public: SocketAddr = "198.51.100.7:40000".parse().unwrap();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let servers = [silent.local_addr().unwrap(), fake_stun(Some(public))];
        let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(7)))
            .unwrap();
        let mapped = query_reflexive(&socket, &servers, Duration::from_secs(2));
        assert_eq!(mapped, Some(public));
        assert_eq!(
            socket.read_timeout().unwrap(),
            Some(Duration::from_millis(7))
        );
        assert_eq!(
            query_reflexive(
                &socket,
                &[silent.local_addr().unwrap()],
                Duration::from_millis(50)
            ),
            None,
            "no answer within the wait"
        );
        assert_eq!(query_reflexive(&socket, &[], Duration::from_secs(1)), None);
    }

    #[test]
    fn reflexive_candidate_is_appended_once_and_within_the_cap() {
        let local: Vec<SocketAddr> = (1..=20)
            .map(|n| SocketAddr::from(([10, 0, 0, n], 5000)))
            .collect();
        let public: SocketAddr = "198.51.100.7:40000".parse().unwrap();
        let joined = with_reflexive(local.clone(), Some(public));
        assert_eq!(joined.len(), MAX_DIRECT_PATH_CANDIDATES);
        assert_eq!(joined.last(), Some(&public));
        assert_eq!(
            with_reflexive(local[..2].to_vec(), Some(local[0])),
            local[..2].to_vec(),
            "a public interface address is not repeated"
        );
        assert_eq!(
            with_reflexive(local[..1].to_vec(), Some("127.0.0.1:9".parse().unwrap())),
            local[..1].to_vec()
        );
        assert_eq!(with_reflexive(Vec::new(), Some(public)), vec![public]);
    }

    #[test]
    fn mapped_address_needs_the_matching_transaction() {
        let mapped: SocketAddr = "203.0.113.9:1234".parse().unwrap();
        let response = test_binding_response([3; 12], mapped);
        assert_eq!(stun_mapped_address(&response, [3; 12]), Some(mapped));
        assert_eq!(stun_mapped_address(&response, [4; 12]), None);
        assert_eq!(stun_request([3; 12])[8..], [3; 12]);
    }

    #[test]
    fn ranks_lan_then_overlay_and_drops_unusable() {
        let ranked = rank_ipv4_candidates([
            Ipv4Addr::new(100, 68, 224, 49),
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(169, 254, 1, 2),
            Ipv4Addr::new(203, 0, 113, 5),
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::new(192, 168, 55, 191),
            Ipv4Addr::new(192, 168, 55, 191),
            Ipv4Addr::UNSPECIFIED,
        ]);
        assert_eq!(
            ranked,
            vec![
                Ipv4Addr::new(192, 168, 55, 191),
                Ipv4Addr::new(100, 68, 224, 49),
                Ipv4Addr::new(8, 8, 8, 8),
            ]
        );
    }

    #[test]
    fn caps_the_candidate_count() {
        let many = (1..=20).map(|n| Ipv4Addr::new(10, 0, 0, n));
        assert_eq!(rank_ipv4_candidates(many).len(), MAX_DIRECT_PATH_CANDIDATES);
    }

    #[test]
    fn parallel_stun_dns_returns_fast_secondary_without_waiting_for_blackholed_primary() {
        let fast_addr: SocketAddr = "198.51.100.2:3478".parse().unwrap();
        let names = vec![
            "blackholed.invalid:19302".to_owned(),
            "healthy.example:3478".to_owned(),
        ];
        let start = Instant::now();
        let resolved = resolve_stun_servers_with(
            &names,
            Duration::from_millis(25),
            Duration::from_secs(2),
            move |name| {
                if name.starts_with("blackholed") {
                    std::thread::sleep(Duration::from_millis(600));
                    None
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                    Some(fast_addr)
                }
            },
        );
        let elapsed = start.elapsed();
        assert_eq!(resolved, vec![fast_addr]);
        assert!(
            elapsed < Duration::from_millis(300),
            "parallel resolution waited too long on blackholed primary: {elapsed:?}"
        );
    }

    #[test]
    fn parallel_stun_dns_dedups_preserves_order_and_handles_empty_or_all_failed() {
        assert!(resolve_stun_servers(&[]).is_empty());

        let a: SocketAddr = "198.51.100.1:3478".parse().unwrap();
        let b: SocketAddr = "198.51.100.2:3478".parse().unwrap();
        let names = vec![
            "a.example:3478".to_owned(),
            "b.example:3478".to_owned(),
            "a-dup.example:3478".to_owned(),
            "fail.example:3478".to_owned(),
        ];
        let resolved = resolve_stun_servers_with(
            &names,
            Duration::from_millis(100),
            Duration::from_secs(1),
            move |name| match name {
                "a.example:3478" | "a-dup.example:3478" => Some(a),
                "b.example:3478" => Some(b),
                _ => None,
            },
        );
        assert_eq!(resolved, vec![a, b]);

        let none = resolve_stun_servers_with(
            &["x:1".to_owned(), "y:2".to_owned()],
            Duration::from_millis(20),
            Duration::from_millis(200),
            |_| None,
        );
        assert!(none.is_empty());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_parallel_stun_dns_with_slow_primary() {
        let fast_addr: SocketAddr = "198.51.100.9:3478".parse().unwrap();
        let names = vec![
            "slow-primary.invalid:19302".to_owned(),
            "fast-secondary.example:3478".to_owned(),
        ];
        let start = Instant::now();
        let resolved = resolve_stun_servers_with(
            &names,
            Duration::from_millis(20),
            Duration::from_secs(2),
            move |name| {
                if name.starts_with("slow-primary") {
                    std::thread::sleep(Duration::from_millis(500));
                    None
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                    Some(fast_addr)
                }
            },
        );
        let elapsed = start.elapsed();
        assert_eq!(resolved, vec![fast_addr]);
        println!(
            "10WH_BENCH parallel_stun_dns_slow_primary resolved={} elapsed_ms={:.3}",
            resolved.len(),
            elapsed.as_secs_f64() * 1000.0
        );
    }
}
