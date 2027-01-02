use crate::remote::auth::{write_private_json, AuthManager};
use crate::remote::backend::RemoteSessionBackend;
use crate::remote::browser_admission::AdmissionController;
use crate::remote::browser_backend::RemoteBrowserBackend;
use crate::remote::device_grants::DeviceGrantStore;
use crate::remote::protocol::{RemoteActiveDesktopSelection, RemoteEventMessage};
use crate::terminal::TerminalService;
use crate::worktree::WorkspaceRegistry;
#[cfg(test)]
use ferryx_remote_core::state::resolve_remote_data_dir;
pub use ferryx_remote_core::state::{
    load_persisted_config, persist_relay_if_off, remote_config_path, remote_data_dir,
    RemoteGatewayConfig, RemoteNetworkMode, RemoteRestartPolicy, REMOTE_GATEWAY_PORT,
};
use parking_lot::RwLock;
use std::collections::HashMap;
#[cfg(test)]
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
use tokio::sync::Notify;
use tokio::sync::{broadcast, watch};

pub type DesktopEventSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;
pub const REMOTE_ACTIVE_SELECTION_CHANGED_EVENT: &str = "remote_active_selection_changed";
pub use ferryx_remote_core::relay_url::DEFAULT_RELAY_URL;

/// Resolves the network interface address a `RemoteNetworkMode` should bind
/// to, beyond the always-on loopback listener.
///
/// Implementations must never return a wildcard (`0.0.0.0`) or loopback
/// address for [`RemoteNetworkMode::LocalNetwork`] or
/// [`RemoteNetworkMode::Tailscale`]: those modes exist specifically to expose
/// the gateway on a *specific* external interface, not on every interface.
pub trait InterfaceResolver: Send + Sync {
    /// Returns the primary non-loopback IPv4 address of this machine on the
    /// local network (e.g. a `192.168.x.x` or `10.x.x.x` address).
    fn local_network_address(&self) -> Result<std::net::Ipv4Addr, String>;

    /// Returns the Tailscale CGNAT IPv4 address (`100.64.0.0/10`) of this
    /// machine, or an error if no Tailscale interface is active.
    fn tailscale_address(&self) -> Result<std::net::Ipv4Addr, String>;

    /// Resolves the extra bind address (if any) required for `mode`, on top
    /// of the baseline loopback listener. Returns `Ok(None)` for modes that
    /// only need loopback (`Off`).
    fn resolve(&self, mode: RemoteNetworkMode) -> Result<Option<std::net::Ipv4Addr>, String> {
        match mode {
            RemoteNetworkMode::Off => Ok(None),
            RemoteNetworkMode::LocalNetwork => self.local_network_address().map(Some),
            RemoteNetworkMode::Tailscale => self.tailscale_address().map(Some),
            RemoteNetworkMode::Relay => Ok(None),
        }
    }
}

/// Returns `true` for addresses in the Tailscale/CGNAT range `100.64.0.0/10`
/// (i.e. `100.64.0.0` through `100.127.255.255`).
pub fn is_tailscale_cgnat_address(addr: &std::net::Ipv4Addr) -> bool {
    let octets = addr.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000
}

#[cfg(any(test, feature = "test-support"))]
type TestOverlayFn = Box<dyn Fn(&std::net::Ipv4Addr) -> Option<bool> + Send + Sync>;
#[cfg(any(test, feature = "test-support"))]
static TEST_OVERLAY_OVERRIDE: parking_lot::Mutex<Option<TestOverlayFn>> =
    parking_lot::Mutex::new(None);

/// P19 (round 2) test hook: forces the Tailscale CLI probe outcome. `Some(Some(b))`
/// = CLI present with verdict `b`; `Some(None)` = CLI unavailable (no proof).
/// The outer `None` leaves the real production probe enabled.
#[cfg(any(test, feature = "test-support"))]
pub static TEST_CLI_PROBE_OVERRIDE: parking_lot::Mutex<Option<Option<bool>>> =
    parking_lot::Mutex::new(None);

#[cfg(any(test, feature = "test-support"))]
pub fn set_test_overlay_proof_override<F>(f: Option<F>)
where
    F: Fn(&std::net::Ipv4Addr) -> Option<bool> + Send + Sync + 'static,
{
    *TEST_OVERLAY_OVERRIDE.lock() = f.map(|func| Box::new(func) as TestOverlayFn);
    // Invalidate proof cache on override change
    *OVERLAY_PROOF_CACHE.lock() = None;
}

static OVERLAY_PROOF_CACHE: parking_lot::Mutex<
    Option<std::collections::HashMap<std::net::Ipv4Addr, (bool, std::time::Instant)>>,
> = parking_lot::Mutex::new(None);

/// Verifies whether `addr` belongs to an active, authoritative trusted overlay (e.g. Tailscale).
/// Fails closed if proof is unavailable. Results are cached briefly (45s).
pub fn verify_active_trusted_overlay(addr: &std::net::Ipv4Addr) -> bool {
    if !is_tailscale_cgnat_address(addr) {
        return false;
    }

    #[cfg(any(test, feature = "test-support"))]
    {
        if let Some(mock) = TEST_OVERLAY_OVERRIDE.lock().as_ref() {
            if let Some(result) = mock(addr) {
                return result;
            }
        }
    }

    let now = std::time::Instant::now();
    {
        let cache = OVERLAY_PROOF_CACHE.lock();
        if let Some(ref map) = *cache {
            if let Some((proven, timestamp)) = map.get(addr) {
                if now.duration_since(*timestamp) < std::time::Duration::from_secs(45) {
                    return *proven;
                }
            }
        }
    }

    let proven = verify_overlay_authoritative(addr);

    {
        let mut cache = OVERLAY_PROOF_CACHE.lock();
        let map = cache.get_or_insert_with(std::collections::HashMap::new);
        map.insert(*addr, (proven, now));
    }

    proven
}

#[cfg(unix)]
fn get_interface_name_for_ipv4(target: &std::net::Ipv4Addr) -> Option<String> {
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return None;
        }
        let mut cursor = head;
        let mut matched_name = None;
        while !cursor.is_null() {
            let iface = &*cursor;
            if !iface.ifa_addr.is_null() && (*iface.ifa_addr).sa_family as i32 == libc::AF_INET {
                let sockaddr_in = iface.ifa_addr as *const libc::sockaddr_in;
                let raw = (*sockaddr_in).sin_addr.s_addr;
                let ip = std::net::Ipv4Addr::from(u32::from_be(raw));
                if &ip == target {
                    let name = std::ffi::CStr::from_ptr(iface.ifa_name)
                        .to_string_lossy()
                        .into_owned();
                    matched_name = Some(name);
                    break;
                }
            }
            cursor = iface.ifa_next;
        }
        libc::freeifaddrs(head);
        matched_name
    }
}

#[cfg(not(unix))]
fn get_interface_name_for_ipv4(_target: &std::net::Ipv4Addr) -> Option<String> {
    None
}

fn probe_tailscale_cli(target: &std::net::Ipv4Addr) -> Option<bool> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(forced) = *TEST_CLI_PROBE_OVERRIDE.lock() {
        return forced;
    }
    let target_str = target.to_string();
    let candidates = [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/usr/local/bin/tailscale",
        "/usr/bin/tailscale",
    ];

    for bin in candidates {
        let output = crate::util::no_window_command(bin)
            .args(["status", "--json"])
            .output();
        if let Ok(out) = output {
            if out.status.success() {
                // Parse structured status JSON and verify exact target IP membership on the local node
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                    if let Some(ips) = val
                        .get("Self")
                        .and_then(|s| s.get("TailscaleIPs"))
                        .and_then(|a| a.as_array())
                    {
                        if ips.iter().any(|ip| ip.as_str() == Some(&target_str)) {
                            return Some(true);
                        }
                    }
                    if let Some(ips) = val.get("TailscaleIPs").and_then(|a| a.as_array()) {
                        if ips.iter().any(|ip| ip.as_str() == Some(&target_str)) {
                            return Some(true);
                        }
                    }
                    return Some(false);
                }
            }
        }
    }
    None
}

fn verify_overlay_authoritative(addr: &std::net::Ipv4Addr) -> bool {
    let iface_name = get_interface_name_for_ipv4(addr);
    verify_overlay_with_interface(iface_name.as_deref(), addr)
}

fn verify_overlay_with_interface(iface_name: Option<&str>, addr: &std::net::Ipv4Addr) -> bool {
    #[cfg(target_os = "macos")]
    {
        let iface_name = match iface_name {
            Some(n) => n,
            None => return false,
        };
        let is_utun = iface_name.starts_with("utun") || iface_name.starts_with("tailscale");
        if !is_utun {
            return false;
        }
        if let Some(cli_result) = probe_tailscale_cli(addr) {
            return cli_result;
        }
        // P19 (round 2): fail closed — an interface-name heuristic alone is
        // NOT authoritative overlay proof. Without positive Tailscale CLI
        // confirmation the CGNAT address stays gated.
        false
    }

    #[cfg(target_os = "linux")]
    {
        let iface_name = match iface_name {
            Some(n) => n,
            None => return false,
        };
        let is_tun = iface_name.starts_with("tailscale")
            || iface_name.starts_with("utun")
            || iface_name.starts_with("tun");
        if !is_tun {
            return false;
        }
        if let Some(cli_result) = probe_tailscale_cli(addr) {
            return cli_result;
        }
        // P19 (round 2): fail closed on Linux as well — tun/utun naming is not
        // authoritative proof of a trusted overlay.
        false
    }

    #[cfg(target_os = "windows")]
    {
        let _ = iface_name;
        if let Some(cli_result) = probe_tailscale_cli(addr) {
            return cli_result;
        }
        let target_str = addr.to_string();
        if let Ok(output) = crate::util::no_window_command("ipconfig")
            .args(["/all"])
            .output()
        {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let sections = stdout.split("\n\n");
            for sec in sections {
                if (sec.contains("Tailscale") || sec.contains("tailscale"))
                    && sec.contains(&target_str)
                {
                    return true;
                }
            }
        }
        false
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (iface_name, addr);
        false
    }
}

/// Enumerates active, non-loopback IPv4 interface addresses on this machine.
#[cfg(unix)]
fn enumerate_ipv4_interface_addresses() -> Result<Vec<std::net::Ipv4Addr>, String> {
    enumerate_ipv4_addresses(false)
}

/// Enumerates active IPv4 interface addresses, optionally including loopback ones.
#[cfg(unix)]
fn enumerate_ipv4_addresses(include_loopback: bool) -> Result<Vec<std::net::Ipv4Addr>, String> {
    use std::net::Ipv4Addr;

    let mut addrs = Vec::new();
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return Err("failed to enumerate network interfaces".into());
        }
        let mut cursor = head;
        while !cursor.is_null() {
            let iface = &*cursor;
            if !iface.ifa_addr.is_null() && (*iface.ifa_addr).sa_family as i32 == libc::AF_INET {
                let flags = iface.ifa_flags as i32;
                let up = flags & libc::IFF_UP != 0;
                let loopback = flags & libc::IFF_LOOPBACK != 0;
                if up && (include_loopback || !loopback) {
                    let sockaddr_in = iface.ifa_addr as *const libc::sockaddr_in;
                    let raw = (*sockaddr_in).sin_addr.s_addr;
                    addrs.push(Ipv4Addr::from(u32::from_be(raw)));
                }
            }
            cursor = iface.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    Ok(addrs)
}

/// Ask the routing table for its source address. UDP connect does not send
/// packets, so this needs a route, not a response from the destination.
fn routed_ipv4_address(destination: &str) -> Result<std::net::Ipv4Addr, String> {
    let probe = || -> std::io::Result<std::net::SocketAddr> {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0")?;
        socket.connect(destination)?;
        socket.local_addr()
    };
    match probe().map_err(|error| format!("route probe to {destination} failed: {error}"))? {
        std::net::SocketAddr::V4(addr)
            if !addr.ip().is_unspecified() && !addr.ip().is_loopback() =>
        {
            Ok(*addr.ip())
        }
        _ => Err(format!(
            "route probe to {destination} found no external IPv4 address"
        )),
    }
}

#[cfg(any(not(any(unix, windows)), test))]
fn portable_ipv4_interface_addresses() -> Result<Vec<std::net::Ipv4Addr>, String> {
    portable_ipv4_interface_addresses_with(routed_ipv4_address)
}

#[cfg(any(not(unix), test))]
fn portable_ipv4_interface_addresses_with(
    mut route: impl FnMut(&str) -> Result<std::net::Ipv4Addr, String>,
) -> Result<Vec<std::net::Ipv4Addr>, String> {
    let mut addresses = Vec::new();
    let mut errors = Vec::new();
    for destination in ["8.8.8.8:80", "100.100.100.100:80"] {
        match route(destination) {
            Ok(address) if !addresses.contains(&address) => addresses.push(address),
            Ok(_) => {}
            Err(error) => errors.push(error),
        }
    }
    if addresses.is_empty() {
        Err(errors.join("; "))
    } else {
        for error in errors {
            tracing::debug!(%error, "optional interface route probe unavailable");
        }
        Ok(addresses)
    }
}

#[cfg(not(any(unix, windows)))]
fn enumerate_ipv4_interface_addresses() -> Result<Vec<std::net::Ipv4Addr>, String> {
    portable_ipv4_interface_addresses()
}

#[cfg(windows)]
fn enumerate_ipv4_interface_addresses() -> Result<Vec<std::net::Ipv4Addr>, String> {
    non_unix_ipv4_interface_addresses_with(routed_ipv4_address, windows_adapters::enumerate)
}

#[cfg(any(windows, test))]
fn non_unix_ipv4_interface_addresses_with(
    route: impl FnMut(&str) -> Result<std::net::Ipv4Addr, String>,
    adapters: impl FnOnce() -> Result<Vec<std::net::Ipv4Addr>, String>,
) -> Result<Vec<std::net::Ipv4Addr>, String> {
    let routed = portable_ipv4_interface_addresses_with(route);
    let mut addresses = adapters()?;
    match routed {
        Ok(routed) => {
            for address in routed {
                if !addresses.contains(&address) {
                    addresses.push(address);
                }
            }
        }
        Err(error) => tracing::debug!(%error, "using adapter inventory without off-link routes"),
    }
    Ok(addresses)
}

#[cfg(windows)]
mod windows_adapters {
    use std::mem::{size_of, MaybeUninit};
    use std::net::Ipv4Addr;
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{IpDadStatePreferred, AF_INET, SOCKADDR_IN};

    pub(super) fn enumerate() -> Result<Vec<Ipv4Addr>, String> {
        // SAFETY: GetAdaptersAddresses honors the supplied capacity and on success
        // initializes the linked records within this allocation. No pointer escapes.
        unsafe {
            enumerate_with(|buffer, size| {
                GetAdaptersAddresses(
                    u32::from(AF_INET),
                    GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                    std::ptr::null(),
                    buffer,
                    size,
                )
            })
        }
    }

    /// # Safety
    /// `query` must obey GetAdaptersAddresses' buffer contract: never write beyond
    /// the input size, and on success provide initialized, aligned, acyclic adapter
    /// and unicast records whose pointers remain valid until traversal completes.
    /// All sockaddr pointers must address at least their advertised length.
    unsafe fn enumerate_with(
        mut query: impl FnMut(*mut IP_ADAPTER_ADDRESSES_LH, &mut u32) -> u32,
    ) -> Result<Vec<Ipv4Addr>, String> {
        let mut size = 15 * 1024u32;
        for _ in 0..3 {
            // Typed backing storage guarantees adapter alignment (unlike Vec<u8>).
            // It is never resized after the API has installed interior pointers.
            let count = (size as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>());
            let mut buffer = Vec::<MaybeUninit<IP_ADAPTER_ADDRESSES_LH>>::new();
            buffer.try_reserve_exact(count).map_err(|error| {
                format!("failed to allocate Windows adapter inventory: {error}")
            })?;
            buffer.resize_with(count, MaybeUninit::zeroed);
            let head = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            match query(head, &mut size) {
                ERROR_BUFFER_OVERFLOW => continue,
                ERROR_NO_DATA => return Ok(Vec::new()),
                NO_ERROR => {
                    // SAFETY: query's success contract guarantees initialized lists
                    // and sockaddr storage. buffer stays alive/unmoved during this
                    // walk; only copied IPv4 values are returned before it is dropped.
                    return Ok(unsafe { collect(head) });
                }
                status => return Err(format!("GetAdaptersAddresses failed: {status}")),
            }
        }
        Err(format!(
            "GetAdaptersAddresses failed after 3 buffer attempts: {ERROR_BUFFER_OVERFLOW}"
        ))
    }

    /// # Safety
    /// `head` must satisfy enumerate_with's successful query list contract.
    unsafe fn collect(mut head: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<Ipv4Addr> {
        let mut addresses = Vec::new();
        // SAFETY: caller guarantees valid initialized acyclic lists for this walk.
        // Null pointers terminate lists; sockaddr length/family are checked before
        // reading IPv4 layout, with read_unaligned avoiding stronger alignment needs.
        unsafe {
            while let Some(adapter) = head.as_ref() {
                if adapter.OperStatus == IfOperStatusUp
                    && adapter.IfType != IF_TYPE_SOFTWARE_LOOPBACK
                {
                    let mut cursor = adapter.FirstUnicastAddress;
                    while let Some(unicast) = cursor.as_ref() {
                        let socket = unicast.Address;
                        if unicast.DadState == IpDadStatePreferred
                            && !socket.lpSockaddr.is_null()
                            && socket.iSockaddrLength >= size_of::<SOCKADDR_IN>() as i32
                            && std::ptr::addr_of!((*socket.lpSockaddr).sa_family).read_unaligned()
                                == AF_INET
                        {
                            let ipv4 = socket.lpSockaddr.cast::<SOCKADDR_IN>().read_unaligned();
                            let address = Ipv4Addr::from(ipv4.sin_addr.S_un.S_addr.to_ne_bytes());
                            if !addresses.contains(&address) {
                                addresses.push(address);
                            }
                        }
                        cursor = unicast.Next;
                    }
                }
                head = adapter.Next;
            }
        }
        addresses
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::NetworkManagement::IpHelper::IP_ADAPTER_UNICAST_ADDRESS_LH;
        use windows_sys::Win32::Networking::WinSock::{IpDadStateTentative, AF_INET6};

        #[repr(C)]
        struct Inventory {
            adapters: [IP_ADAPTER_ADDRESSES_LH; 3],
            unicast: [IP_ADAPTER_UNICAST_ADDRESS_LH; 7],
            sockets: [SOCKADDR_IN; 7],
        }

        #[test]
        fn native_inventory_walk_filters_records_and_preserves_cgnat() {
            // Given: typed records stored inside the production-owned API buffer.
            // SAFETY: fixture fits the supplied size/alignment, zero is valid for
            // these C integer/union/raw-pointer structs. All linked pointers stay
            // within the buffer and are installed after its final allocation.
            let result = unsafe {
                enumerate_with(|buffer, size| {
                    assert!(size_of::<Inventory>() <= *size as usize);
                    assert!(
                        std::mem::align_of::<Inventory>()
                            <= std::mem::align_of::<IP_ADAPTER_ADDRESSES_LH>()
                    );
                    let fixture = buffer.cast::<Inventory>();
                    fixture.write(std::mem::zeroed());
                    let adapters = std::ptr::addr_of_mut!((*fixture).adapters)
                        .cast::<IP_ADAPTER_ADDRESSES_LH>();
                    let unicast = std::ptr::addr_of_mut!((*fixture).unicast)
                        .cast::<IP_ADAPTER_UNICAST_ADDRESS_LH>();
                    let sockets = std::ptr::addr_of_mut!((*fixture).sockets).cast::<SOCKADDR_IN>();
                    for index in 0..3 {
                        (*adapters.add(index)).OperStatus = IfOperStatusUp;
                        (*adapters.add(index)).FirstUnicastAddress = unicast;
                        if index < 2 {
                            (*adapters.add(index)).Next = adapters.add(index + 1);
                        }
                    }
                    (*adapters).OperStatus = 0; // down adapter
                    (*adapters.add(1)).IfType = IF_TYPE_SOFTWARE_LOOPBACK;
                    (*adapters.add(2)).FirstUnicastAddress = unicast.add(1);
                    for index in 0..7 {
                        (*unicast.add(index)).DadState = IpDadStatePreferred;
                        (*unicast.add(index)).Address.lpSockaddr = sockets.add(index).cast();
                        (*unicast.add(index)).Address.iSockaddrLength =
                            size_of::<SOCKADDR_IN>() as i32;
                        (*sockets.add(index)).sin_family = AF_INET;
                        (*sockets.add(index)).sin_addr.S_un.S_addr =
                            u32::from_ne_bytes([10, 0, 0, index as u8]);
                        if index < 6 {
                            (*unicast.add(index)).Next = unicast.add(index + 1);
                        }
                    }
                    (*sockets.add(1)).sin_family = AF_INET6;
                    (*unicast.add(2)).Address.iSockaddrLength = 1;
                    (*unicast.add(3)).Address.lpSockaddr = std::ptr::null_mut();
                    (*unicast.add(4)).DadState = IpDadStateTentative;
                    (*sockets.add(5)).sin_addr.S_un.S_addr = u32::from_ne_bytes([100, 88, 12, 4]);
                    (*sockets.add(6)).sin_addr.S_un.S_addr = u32::from_ne_bytes([192, 168, 50, 7]);
                    NO_ERROR
                })
            };
            // When / Then: production traversal copies network-order IPv4 values;
            // down/loopback adapters and unusable unicast records contribute none.
            let addresses = result.expect("native inventory");
            assert_eq!(
                addresses,
                [
                    Ipv4Addr::new(100, 88, 12, 4),
                    Ipv4Addr::new(192, 168, 50, 7)
                ]
            );
            assert_eq!(
                super::super::select_local_network_address(addresses, None),
                Some(Ipv4Addr::new(192, 168, 50, 7))
            );
        }

        #[test]
        fn native_buffer_overflow_retries_with_aligned_larger_storage() {
            let mut calls = 0;
            // SAFETY: first call writes no records and requests a larger buffer;
            // second initializes one terminal C adapter with no unicast records.
            let result = unsafe {
                enumerate_with(|buffer, size| {
                    calls += 1;
                    assert!(buffer.is_aligned());
                    if calls == 1 {
                        *size = 32 * 1024;
                        ERROR_BUFFER_OVERFLOW
                    } else {
                        assert_eq!(*size, 32 * 1024);
                        buffer.write(std::mem::zeroed());
                        NO_ERROR
                    }
                })
            };
            assert_eq!(calls, 2);
            assert_eq!(result, Ok(Vec::new()));
        }

        #[test]
        fn native_buffer_overflow_is_bounded() {
            let mut calls = 0;
            // SAFETY: error-only query never provides records to traverse.
            let result = unsafe {
                enumerate_with(|_, size| {
                    calls += 1;
                    *size += 1024;
                    ERROR_BUFFER_OVERFLOW
                })
            };
            assert_eq!(calls, 3);
            assert!(result.is_err());
        }

        #[test]
        fn native_api_no_data_is_empty_and_failure_is_not_success() {
            // SAFETY: neither return status permits buffer traversal.
            let empty = unsafe { enumerate_with(|_, _| ERROR_NO_DATA) };
            // SAFETY: error-only query does not initialize or expose records.
            let failure = unsafe { enumerate_with(|_, _| 5) };
            assert_eq!(empty, Ok(Vec::new()));
            assert!(failure.is_err());
        }
    }
}

fn select_local_network_address(
    addresses: impl IntoIterator<Item = std::net::Ipv4Addr>,
    routed: Option<std::net::Ipv4Addr>,
) -> Option<std::net::Ipv4Addr> {
    addresses
        .into_iter()
        .chain(routed)
        .filter(|addr| {
            !addr.is_unspecified()
                && !addr.is_loopback()
                && !addr.is_link_local()
                && !addr.is_multicast()
                && !addr.is_broadcast()
                && !is_tailscale_cgnat_address(addr)
        })
        .min_by_key(|addr| (Some(*addr) != routed, !addr.is_private()))
}

/// Default [`InterfaceResolver`] backed by routing probes and the operating
/// system's active interface list on Unix and Windows.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemInterfaceResolver;

impl InterfaceResolver for SystemInterfaceResolver {
    fn local_network_address(&self) -> Result<std::net::Ipv4Addr, String> {
        match routed_ipv4_address("8.8.8.8:80") {
            Ok(routed) => {
                if let Some(address) = select_local_network_address([], Some(routed)) {
                    return Ok(address);
                }
            }
            Err(error) => tracing::debug!(%error, "using interface list for LAN resolution"),
        }
        select_local_network_address(enumerate_ipv4_interface_addresses()?, None)
            .ok_or_else(|| "no active local network IPv4 interface found".into())
    }

    fn tailscale_address(&self) -> Result<std::net::Ipv4Addr, String> {
        enumerate_ipv4_interface_addresses()?
            .into_iter()
            .find(|addr| is_tailscale_cgnat_address(addr) && verify_active_trusted_overlay(addr))
            .ok_or_else(|| "no active Tailscale IPv4 interface found".into())
    }
}

#[derive(Debug, Clone)]
struct WorkspaceCacheEntry {
    snapshot: Arc<crate::remote::server::WorkspaceSnapshotCache>,
    revision: u64,
    created_at: std::time::Instant,
}

pub const WORKSPACE_SNAPSHOT_REFRESH_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Monotonic source for [`RemoteGatewayState::relay_epoch`].
pub static RELAY_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(any(test, feature = "test-support"))]
pub type SnapshotPostBuildHook = Arc<RwLock<Option<Arc<dyn Fn() + Send + Sync>>>>;

/// Test-only stand-in for the machine journal's session ownership answer.
#[cfg(any(test, feature = "test-support"))]
pub type MachineOwnedOverride = RwLock<Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>>;

/// What the daemon's process listings say of a pane's agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneAgent {
    /// An agent's process is in the pane.
    Listed,
    /// The agent was seen leaving, and none was seen since.
    Left,
}

pub struct RemoteGatewayState {
    pub config: RwLock<RemoteGatewayConfig>,
    pub auth_manager: Arc<AuthManager>,
    pub terminal_service: Arc<TerminalService>,
    /// Session-owning daemon epoch, supplied by the daemon at construction.
    pub daemon_epoch: AtomicU64,
    /// This gateway incarnation's reference-chat owner identity.
    ///
    /// Minted here, once per incarnation, and published beside `referenceHostId` on the
    /// capability document. It is deliberately NOT an environment value and NOT read from the
    /// request: a caller cannot choose it, which is what makes a target naming a different owner
    /// a real refusal instead of an echo of the caller's own string.
    pub reference_owner_id: String,
    /// Explicit stores keep identity alongside auth, including private fixtures.
    pub identity_dir: Option<PathBuf>,
    /// In-memory cache of the loaded machine identity keyed by its directory path so hot routes
    /// (`createSession`, terminal WS upgrade) avoid blocking disk reads of `identity.json`.
    pub identity_cache: parking_lot::Mutex<Option<(PathBuf, crate::remote::auth::MachineIdentity)>>,
    #[cfg(any(test, feature = "test-support"))]
    pub identity_probe: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(any(test, feature = "test-support"))]
    pub browse_home: RwLock<Option<PathBuf>>,
    #[cfg(any(test, feature = "test-support"))]
    pub browse_probe: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(any(test, feature = "test-support"))]
    pub agent_history_home: RwLock<Option<PathBuf>>,
    /// Test override for the forwarded RPC socket path. Absent in production, where the path
    /// is `$HOME/.ferryx-cloud/rpc.sock` and no caller can influence it.
    #[cfg(any(test, feature = "test-support"))]
    pub cloud_socket_target: RwLock<Option<PathBuf>>,
    pub session_backend: Arc<dyn RemoteSessionBackend>,
    /// Absent for legacy/test constructors. Presence enables no future API.
    pub machine_services: Option<Arc<crate::daemon::MachineServices>>,
    /// Observer readings a supervisor waits on. The sequence matches machine events once attached.
    pub agent_events: Arc<crate::agent_control::events::AgentEventBus>,
    /// Owning-host transcript metadata watches. Advisory frames only; the relay does not build them.
    pub history_watch: Arc<crate::remote::reference_chat::watch::ReferenceHistoryWatch>,
    /// Dropped with the gateway so the watch poller stops. Not held by the poller.
    _history_watch_stop: crate::remote::reference_chat::watch::HistoryWatchStop,
    /// Per-session memo of reference-chat screen reconstructions.
    pub reference_screens: Arc<crate::remote::reference_chat::screen_cache::ReferenceScreenCache>,
    /// Output-driven per-session observer. Installed by the daemon after the gateway exists.
    pub agent_observers: Arc<crate::daemon::agent_observer::AgentObserverHub>,
    /// What the last process listing says of each pane's agent; no entry when it says nothing.
    pub pane_agents: watch::Sender<std::collections::HashMap<String, PaneAgent>>,
    /// Machine switch on top of the machine Control grant, plus excluded devices. Off on a fresh
    /// install; loaded from and saved to `agent-control.json` beside the auth store.
    pub agent_control_policy: Arc<crate::agent_control::policy::AgentControlPolicy>,
    /// Where `agent_control_policy` is saved. `None` keeps the setting in memory only.
    agent_control_path: Option<PathBuf>,
    /// Bounded audit of agent-control calls, including the device id. Not the workspace journal.
    pub agent_control_audit: Arc<crate::agent_control::policy::AgentControlAudit>,
    /// Highest supervisor lease fence seen per account (`supervisor-fence.json`, beside the
    /// auth store); a fenced agent-control request below it is refused.
    pub supervisor_fence: Arc<crate::agent_control::fence::FenceRatchet>,
    /// Phone push: APNs registrations and mutes keyed by paired device, beside the auth store.
    pub push: Arc<crate::remote::push::PushService>,
    /// Unified serialized mobile push dispatcher (`WP-4`).
    pub push_actor: Arc<crate::remote::push_actor::PushActor>,
    /// Monotonic counter incremented whenever a mobile client reports foreground visibility.
    foreground_visit_seq: AtomicU64,
    /// Latest `foreground_visit_seq` observed per `device_id`.
    last_foreground_seq: parking_lot::Mutex<std::collections::HashMap<String, u64>>,
    /// Held `DecisionGate` session refs tracked so bare-ID acks cancel matching `SessionRef`s.
    held_decision_refs: parking_lot::Mutex<std::collections::BTreeSet<String>>,
    /// Bounded queue of recent ack targets to drop matching held `DecisionGate` entries on flush.
    pending_decision_acks: parking_lot::Mutex<std::collections::VecDeque<String>>,
    /// Authoritative multiplexed desktop presence state keyed by window label so A-blur vs
    /// B-focus across multiple desktop windows never races, and stale reports expire.
    desktop_presence: RwLock<RemoteDesktopPresenceState>,
    /// New-card dedupe and the 30 s batch window for decision pushes (hub policy).
    pub decision_gate: ferryx_hub_proto::supervisor::push_policy::DecisionGate,
    /// Which phone or browser clients show the panel right now; any one holds pushes back.
    pub panel_presence: ferryx_hub_proto::supervisor::push_policy::PanelPresence,
    panel_push_started: std::sync::atomic::AtomicBool,
    /// Per session ref, the stamp of the newest `panel.session` frame fed to phone push. Its
    /// lock keeps one session's frames from overtaking each other.
    panel_frame_order:
        parking_lot::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<i64>>>>,
    #[cfg(any(test, feature = "test-support"))]
    pub machine_owned_override: MachineOwnedOverride,
    decision_batch_seq: AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    direct_decision_seq: std::sync::atomic::AtomicU64,
    pub workspace_registry: WorkspaceRegistry,
    pub ssh_store_path: RwLock<Option<PathBuf>>,
    pub active_selection: RwLock<Option<RemoteActiveDesktopSelection>>,
    pub active_selection_tx: watch::Sender<Option<RemoteActiveDesktopSelection>>,
    /// Per-device grant store (todo 9): what each paired device MAY access,
    /// separate from `active_selection` (what the desktop currently views).
    /// Persisted beside the auth store so grants survive crash, handover and
    /// upgrade; a revoked device's grant is deleted through the revocation hook.
    pub device_grants: Arc<DeviceGrantStore>,
    /// Per-device focus/selection state (todo 11): what each remote device
    /// currently focuses, independent of the desktop's own selection and of every
    /// other device. A remote socket watches only its own device's selection, so a
    /// desktop focus change or a sibling device's move never closes it. Desktop
    /// focus is never changed from remote.
    pub device_focus: Arc<crate::remote::device_selection::DeviceFocusStore>,
    pub active_session_tx: watch::Sender<Option<String>>,
    pub event_tx: broadcast::Sender<String>,
    pub is_running: RwLock<bool>,
    pub bound_address: RwLock<Option<String>>,
    /// Bumped by every primary listener start; a stopped listener clears `is_running`,
    /// `bound_address` and `published_origins` only while it is still the latest, so a
    /// listener that drains after its replacement started cannot report the gateway stopped.
    pub primary_listener_epoch: std::sync::atomic::AtomicU64,
    /// Origins of this machine's saved paired hosts. A browser page served by one of them may
    /// call this gateway's `/api/v1/*` routes cross-origin, so the CORS allowlist admits them.
    pub cors_saved_host_origins: RwLock<Vec<String>>,
    /// Where this machine currently says it can be reached without the relay, as classified
    /// when its audiences were last configured. Served on `GET /api/v1/capabilities` so a
    /// paired client can race a direct path against the relay. Live listener state only: it is
    /// cleared when the gateway stops, and never contains the loopback listener's address.
    pub published_origins: RwLock<Vec<crate::paired_host::inventory::PublishedOrigin>>,
    config_path: Option<PathBuf>,
    pub desktop_event_sink: RwLock<Option<DesktopEventSink>>,
    /// Which relay owner published `relay_client`, so a stopping relay clears only its own
    /// entry and never a newer owner's.
    pub relay_epoch: RwLock<Option<u64>>,
    /// The relay client owned by the running gateway. The daemon asks it to mint an attach
    /// session, so a client can reach this machine without holding any relay credential.
    pub relay_client: RwLock<Option<crate::remote::relay_client::RelayClient>>,
    /// Single-use socket tickets minted for direct-gateway WebSocket upgrades.
    ///
    /// The browser `WebSocket` constructor cannot set an `Authorization` header, so a
    /// direct connection previously put the PERMANENT device token in the URL query,
    /// where it lands in gateway access logs and browser history. A ticket is minted
    /// from the bearer over HTTP, scoped to one target, expires in
    /// [`SOCKET_TICKET_TTL_SECS`], and is removed on first use.
    ///
    /// Maps ticket -> (device token, target, expiry unix seconds).
    pub socket_tickets:
        parking_lot::Mutex<std::collections::HashMap<String, (String, String, u64)>>,
    /// Active capability-token media streams served on `/api/v1/workspace/worktree-file-stream/{token}`.
    pub worktree_file_streams: Arc<crate::remote::worktree_file_stream::WorktreeFileStreamRegistry>,
    pub host_lease: Arc<crate::remote::direct_lease::HostLeaseState>,
    /// Loopback source address of each live direct bridge stream -> its QUIC datagram peer.
    pub direct_datagram_peers: Arc<crate::paired_host::direct::datagram::LoopbackPeerRegistry>,
    /// Gateway connections opened inside an authenticated attach session -> that session's
    /// device key (D1.12). The process registry, which the relay client registers into too.
    pub attach_peers: Arc<crate::remote::session_transport::AttachPeerRegistry>,
    /// WebRTC DataChannel direct sessions of browser and mobile-webview clients (D1.3).
    pub webrtc_direct: Arc<crate::remote::webrtc_direct::WebRtcDirectManager>,
    /// Account-relay enrollment decision for the account-gated direct path. Resolved once at
    /// remote-server startup on a blocking worker, never per offer on the reactor. `false`
    /// leaves LAN, static-token and selfhost direct trust paths untouched.
    pub host_lease_required: std::sync::atomic::AtomicBool,
    /// One-shot guard so listener restarts inside one process cannot start the lease renewal
    /// loop or its cancellation watch twice.
    pub host_lease_wired: std::sync::atomic::AtomicBool,
    pub browser_backend: parking_lot::RwLock<Arc<dyn RemoteBrowserBackend>>,
    /// The daemon's own off-screen browser, set once by the daemon; `None` in the desktop app's
    /// gateway and in tests that do not ask for it.
    headless_browser:
        RwLock<Option<Arc<crate::remote::headless_browser_backend::HeadlessBrowserBackend>>>,
    /// Optional [`BrowserAgentHost`] explicitly installed on this gateway (for `/api/v1/browser/agent`).
    browser_agent_host: RwLock<Option<Arc<dyn crate::browser::agent::BrowserAgentHost>>>,
    /// Optional daemon-owned browser registry (`<data>/browser/registry.sqlite`), used for
    /// Machine + Control tab listing (`instances`, `agent_tabs`, asleep `shared_tabs`).
    browser_registry: RwLock<Option<Arc<crate::daemon::browser_registry::BrowserRegistryService>>>,
    /// Optional approval seam for Todo 13's remote-attested approval route on high-risk browser
    /// operations (`cookies`, `storage`, `state_export`, `state_import`, `upload`, `vault`).
    remote_browser_approval_hook:
        RwLock<Option<Arc<dyn crate::remote::browser_agent_ws::RemoteBrowserApprovalHook>>>,
    /// Bounded audit log of forwarded controller identities received on `/api/v1/browser/agent`.
    pub forwarded_controller_audit: Arc<crate::remote::browser_agent_ws::ForwardedControllerAudit>,
    pub admission_controller: Arc<AdmissionController>,
    /// Active and recently resolved browser handoff records keyed by `browser_id`.
    browser_handoffs: RwLock<HashMap<String, crate::remote::server::BrowserHandoffRecord>>,
    /// The daemon-owned remote desktop host behind `/api/v1/remote-desktop/*`.
    #[cfg(feature = "remote-desktop")]
    pub remote_desktop: Arc<crate::remote::remote_desktop::RemoteDesktopHost>,
    pub browser_service_epoch: AtomicU64,
    /// The daemon's paired-host service, set once by the daemon. The HTTP gateway forwards a
    /// paired computer's stop or decision answer through it in-process, as the calling device.
    paired_hosts: RwLock<Option<crate::paired_host::service::PairedHostService>>,
    /// The daemon's watcher over its paired hosts' agent sessions, set once at boot. The panel and
    /// fleet routes read paired sessions from it whether or not a hub runs. Held weakly: the
    /// daemon owns it, and a gateway that outlives the daemon must not keep its feed open.
    paired_fleet:
        RwLock<Option<std::sync::Weak<crate::paired_host::fleet_watcher::PairedFleetWatcher>>>,
    /// The daemon generation's vault broker slot, set once by the daemon.
    ///
    /// Every `vaultSyncV1` route needs it: enrollment and sync are owner operations, and the
    /// broker is the only place the owner identity, presence boundary and signed audit chain
    /// exist. A gateway without it refuses `vaultSyncV1` instead of acting unowned, which is why
    /// this stays `None` for a GUI-hosted gateway and for every test that does not ask for it.
    vault: RwLock<Option<Arc<crate::vault::VaultBrokerSlot>>>,
    /// Remote-attested approval service for vault + headless browser approvals (plan todo 13).
    remote_approvals: Arc<crate::remote::remote_approval::RemoteApprovalService>,
    /// One-shot, sealed, signed, memory-only single-site login handoff coordinator (plan todo 15).
    login_handoff: Arc<crate::browser::login_handoff::LoginHandoffService>,
    snapshot_cache: RwLock<Option<WorkspaceCacheEntry>>,
    snapshot_lock: tokio::sync::Mutex<()>,
    #[cfg(any(test, feature = "test-support"))]
    snapshot_build_count: Arc<AtomicU64>,
    #[cfg(any(test, feature = "test-support"))]
    snapshot_build_completed: Notify,
    #[cfg(any(test, feature = "test-support"))]
    snapshot_post_build_hook: SnapshotPostBuildHook,
    /// Opaque host extension slot owned by `src-tauri::hub_runtime` (flights and test hooks) so
    /// this crate carries zero dependency on `ferryx-hub`.
    pub supervisor_ext: std::sync::OnceLock<Arc<dyn std::any::Any + Send + Sync>>,
    /// Keeps the host out of system sleep while a remote client is active.
    pub activity_lease: crate::remote::activity_lease::ActivityLease,
    /// Server-managed detached async remote command jobs (`execJobsV1`).
    pub exec_jobs: Arc<crate::remote::exec_jobs::ExecJobRegistry>,
    /// The agent-stamp writer thread. It writes into the machine journal's directory, so the
    /// gateway ends and joins it when dropped rather than leaving it running past its owner.
    agent_stamp_writer: parking_lot::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for RemoteGatewayState {
    fn drop(&mut self) {
        self.exec_jobs.shutdown_all();
        self.finish_agent_stamp_writer();
    }
}

impl RemoteGatewayState {
    /// The socket the cloud socket-forward route copies bytes to.
    ///
    /// Production always answers the fixed host path, so no caller can reach another socket.
    /// Tests may point it at their own listener.
    pub fn cloud_socket_target(&self) -> Option<PathBuf> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(target) = self.cloud_socket_target.read().clone() {
            return Some(target);
        }
        crate::remote::cloud_socket::rpc_socket_path()
    }

    /// Initializes or retrieves the typed host extension stored in [`Self::supervisor_ext`].
    pub fn supervisor_ext_or_init<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> &T {
        let any = self.supervisor_ext.get_or_init(|| Arc::new(init()));
        any.downcast_ref::<T>()
            .expect("supervisor_ext initialized with mismatched type")
    }

    /// Derive both gateway handles from the authority before publication.
    pub fn with_machine_services(
        mut self,
        sessions: impl crate::machine_backend::IntoMachineDaemonBackend,
    ) -> Self {
        let sessions = sessions.into_machine_daemon_backend();
        let workspaces = sessions.workspaces();
        self.workspace_registry = workspaces.registry.clone();
        self.session_backend = sessions.as_session_backend();
        *self.agent_stamp_writer.lock() =
            install_agent_stamp_persistence(&self.agent_events, &workspaces);
        let bus = Arc::clone(&self.agent_events);
        sessions.set_session_removed_sink(Arc::new(move |id| {
            bus.remove_session(id);
        }));
        self.machine_services = Some(Arc::new(crate::daemon::MachineServices {
            sessions,
            workspaces,
        }));
        self
    }

    /// Whether the agent of `session_id` was seen leaving its pane and none was seen there since,
    /// whatever is in front now, as an entry reports it (`agentReleased`). `false` for an SSH pane:
    /// its processes run elsewhere, and its release is a guess from its silence. `None` without the
    /// machine's daemon.
    pub fn agent_released(&self, session_id: &str) -> Option<bool> {
        let services = self.machine_services.as_ref()?;
        Some(
            !self.terminal_service.remote().contains(session_id)
                && services.sessions.session_agent_released(session_id),
        )
    }

    /// Whether the last process listing shows an agent in the pane of `session_id`.
    pub fn agent_listed(&self, session_id: &str) -> bool {
        self.pane_agents.borrow().get(session_id) == Some(&PaneAgent::Listed)
    }

    /// Records what a process listing says of one pane, see [`Self::pane_agents`].
    pub fn note_pane_agent(&self, session_id: &str, agent: Option<PaneAgent>) {
        self.pane_agents.send_if_modified(|panes| {
            let before = match agent {
                Some(agent) => panes.insert(session_id.to_owned(), agent),
                None => panes.remove(session_id),
            };
            before != agent
        });
    }

    /// Forgets the panes `live` does not name.
    pub fn retain_pane_agents(&self, live: impl Fn(&str) -> bool) {
        self.pane_agents.send_if_modified(|panes| {
            let before = panes.len();
            panes.retain(|id, _| live(id));
            panes.len() != before
        });
    }

    /// Attaches the daemon's vault broker slot so `vaultSyncV1` routes can reach the owner
    /// surface. Called once, by the daemon, right after the gateway exists.
    #[must_use]
    pub fn with_vault(self, vault: Arc<crate::vault::VaultBrokerSlot>) -> Self {
        self.set_vault_broker(vault);
        self
    }

    /// The daemon's vault broker slot, if this gateway was wired to one.
    ///
    /// Every vault route reads the slot through here, so sync and requests from other machines
    /// talk to the same broker.
    #[must_use]
    pub fn vault_broker(&self) -> Option<Arc<crate::vault::VaultBrokerSlot>> {
        self.vault.read().clone()
    }

    /// Attaches (or replaces) the vault broker slot after construction.
    pub fn set_vault_broker(&self, vault: Arc<crate::vault::VaultBrokerSlot>) {
        self.remote_approvals.set_vault_broker(Arc::clone(&vault));
        self.login_handoff.set_vault_broker(Arc::clone(&vault));
        *self.vault.write() = Some(vault);
    }

    /// Remote-attested approval coordinator (plan todo 13) bound to this gateway.
    #[must_use]
    pub fn remote_approvals(&self) -> Arc<crate::remote::remote_approval::RemoteApprovalService> {
        Arc::clone(&self.remote_approvals)
    }

    /// Single-site login handoff coordinator (plan todo 15) bound to this gateway.
    #[must_use]
    pub fn login_handoff(&self) -> Arc<crate::browser::login_handoff::LoginHandoffService> {
        Arc::clone(&self.login_handoff)
    }

    /// Ends the agent-stamp writer after it has written everything queued, and waits for it. The
    /// writer batches for `AGENT_STAMP_WRITE_WINDOW` and writes into the machine journal's
    /// directory, so dropping the gateway calls this, and a test that removes that directory
    /// while the gateway lives calls it first. Publishes after it are not persisted. Clearing the
    /// sink disconnects the writer's queue, which wakes it at once (it does not wait out the
    /// window), so the join waits for at most one journal write.
    pub fn finish_agent_stamp_writer(&self) {
        self.agent_events.clear_stamp_sink();
        if let Some(writer) = self.agent_stamp_writer.lock().take() {
            if writer.join().is_err() {
                tracing::error!(
                    "the agent stamp writer panicked; its last stamps were not written"
                );
            }
        }
    }

    pub fn new(
        terminal_service: impl crate::IntoTerminalRuntimeArc,
        workspace_registry: WorkspaceRegistry,
    ) -> Self {
        let terminal_service = terminal_service.into_terminal_runtime_arc();
        Self::new_with_paths_and_service(
            Arc::clone(&terminal_service) as Arc<dyn RemoteSessionBackend>,
            terminal_service,
            workspace_registry,
            None,
            None,
        )
    }

    pub fn new_with_backend(
        session_backend: Arc<dyn RemoteSessionBackend>,
        workspace_registry: WorkspaceRegistry,
    ) -> Self {
        Self::new_with_paths_backend(session_backend, workspace_registry, None, None)
    }

    pub fn new_persistent(
        terminal_service: impl crate::IntoTerminalRuntimeArc,
        workspace_registry: WorkspaceRegistry,
    ) -> Self {
        let terminal_service = terminal_service.into_terminal_runtime_arc();
        Self::new_persistent_with_service(
            Arc::clone(&terminal_service) as Arc<dyn RemoteSessionBackend>,
            terminal_service,
            workspace_registry,
        )
    }

    pub fn new_persistent_with_backend(
        session_backend: Arc<dyn RemoteSessionBackend>,
        workspace_registry: WorkspaceRegistry,
    ) -> Self {
        Self::new_persistent_with_service(
            session_backend,
            Arc::new(TerminalService::default()),
            workspace_registry,
        )
    }

    pub fn new_persistent_with_service(
        session_backend: Arc<dyn RemoteSessionBackend>,
        terminal_service: impl crate::IntoTerminalRuntimeArc,
        workspace_registry: WorkspaceRegistry,
    ) -> Self {
        let base = remote_data_dir();
        if base.is_none() {
            tracing::warn!(
                "no per-user data directory could be resolved; remote pairing state will be \
                 kept in memory only and lost on exit"
            );
        }
        Self::new_with_paths_and_service(
            session_backend,
            terminal_service,
            workspace_registry,
            base.as_ref().map(|base| base.join("remote-config.json")),
            base.as_ref().map(|base| base.join("remote-auth.json")),
        )
    }

    pub fn new_with_paths(
        terminal_service: impl crate::IntoTerminalRuntimeArc,
        workspace_registry: WorkspaceRegistry,
        config_path: Option<PathBuf>,
        auth_path: Option<PathBuf>,
    ) -> Self {
        let terminal_service = terminal_service.into_terminal_runtime_arc();
        Self::new_with_paths_and_service(
            Arc::clone(&terminal_service) as Arc<dyn RemoteSessionBackend>,
            terminal_service,
            workspace_registry,
            config_path,
            auth_path,
        )
    }

    pub fn new_with_paths_backend(
        session_backend: Arc<dyn RemoteSessionBackend>,
        workspace_registry: WorkspaceRegistry,
        config_path: Option<PathBuf>,
        auth_path: Option<PathBuf>,
    ) -> Self {
        Self::new_with_paths_and_service(
            session_backend,
            Arc::new(TerminalService::default()),
            workspace_registry,
            config_path,
            auth_path,
        )
    }

    pub fn new_with_paths_and_service(
        session_backend: Arc<dyn RemoteSessionBackend>,
        terminal_service: impl crate::IntoTerminalRuntimeArc,
        workspace_registry: WorkspaceRegistry,
        config_path: Option<PathBuf>,
        auth_path: Option<PathBuf>,
    ) -> Self {
        let terminal_service = terminal_service.into_terminal_runtime_arc();
        let (event_tx, _) = broadcast::channel(1024);
        let (active_selection_tx, _) = watch::channel(None);
        let (active_session_tx, _) = watch::channel(None);
        let config = config_path
            .as_deref()
            .and_then(load_persisted_config)
            .unwrap_or_default();
        let agent_events = Arc::new(crate::agent_control::events::AgentEventBus::new(
            crate::agent_control::events::AGENT_EVENT_RETAIN,
        ));
        let (history_watch, history_watch_stop) =
            crate::remote::reference_chat::watch::ReferenceHistoryWatch::new(Arc::clone(
                &agent_events,
            ));
        let agent_observers = Arc::new(crate::daemon::agent_observer::AgentObserverHub::new(
            Arc::clone(&terminal_service),
            Arc::clone(&agent_events),
        ));
        let identity_dir = auth_path
            .as_deref()
            .and_then(|path| path.parent())
            .map(PathBuf::from);
        let auth_manager = Arc::new(AuthManager::with_persistence(auth_path));
        let device_grants =
            Arc::new(DeviceGrantStore::load(identity_dir.as_ref().map(|dir| {
                dir.join(crate::remote::device_grants::DEVICE_GRANTS_FILE)
            })));
        // Grants of devices pruned while the daemon was down (idle expiry,
        // revocation journal) must not survive a restart either.
        if let Err(error) =
            device_grants.retain_devices(&|device_id| auth_manager.live_device(device_id).is_some())
        {
            tracing::warn!("dropping grants of unpaired devices failed: {error}");
        }
        let paired: Vec<String> = auth_manager
            .list_devices()
            .into_iter()
            .map(|device| device.id)
            .collect();
        if let Err(error) = device_grants.seed_pre_grant(&paired) {
            tracing::warn!("seeding pre-grant devices failed: {error}");
        }
        let agent_control_path = identity_dir
            .as_ref()
            .map(|dir| dir.join(crate::agent_control::policy::AGENT_CONTROL_FILE));
        let agent_control_policy =
            Arc::new(crate::agent_control::policy::AgentControlPolicy::load(
                agent_control_path.as_deref(),
                || {
                    auth_manager.list_devices().iter().any(|device| {
                        device.access_scope == crate::remote::auth::DeviceAccessScope::Machine
                            && device.permission == crate::remote::auth::DevicePermission::Control
                    })
                },
            ));
        let agent_control_audit =
            Arc::new(crate::agent_control::policy::AgentControlAudit::default());
        let supervisor_fence = Arc::new(crate::agent_control::fence::FenceRatchet::load(
            identity_dir
                .as_ref()
                .map(|dir| dir.join(crate::agent_control::fence::SUPERVISOR_FENCE_FILE)),
        ));
        let push = Arc::new(crate::remote::push::PushService::new(
            identity_dir.as_deref(),
        ));
        // A device pruned while the daemon was down (idle expiry, revocation journal) must not
        // keep receiving pushes after a restart.
        if let Err(error) = push
            .store
            .retain_apns_devices(|device_id| auth_manager.live_device(device_id).is_some())
        {
            tracing::warn!("dropping APNs tokens of unpaired devices failed: {error}");
        }
        {
            let push = Arc::clone(&push);
            auth_manager.on_device_revoked(Arc::new(move |device_id: &str| {
                if let Err(error) = push.store.revoke_apns_device(device_id) {
                    tracing::warn!("dropping a revoked device's APNs tokens failed: {error}");
                }
            }));
        }
        #[cfg(feature = "remote-desktop")]
        let remote_desktop = Arc::new(crate::remote::remote_desktop::RemoteDesktopHost::new(
            // Explicit stores (fixtures, isolated daemons) keep RD state beside their auth store.
            identity_dir
                .as_ref()
                .map(|dir| dir.join("remote-desktop"))
                .or_else(crate::remote::remote_desktop::default_dir),
        ));
        #[cfg(feature = "remote-desktop")]
        {
            // A revoked device's remote desktop key must stop authenticating with its token.
            let remote_desktop = Arc::clone(&remote_desktop);
            auth_manager.on_device_revoked(Arc::new(move |device_id: &str| {
                remote_desktop.revoke_device(device_id);
            }));
        }
        let exec_jobs = Arc::new(crate::remote::exec_jobs::ExecJobRegistry::new());
        {
            let exec_jobs = Arc::clone(&exec_jobs);
            auth_manager.on_device_revoked(Arc::new(move |device_id: &str| {
                exec_jobs.revoke_device(device_id);
            }));
        }
        let worktree_file_streams =
            Arc::new(crate::remote::worktree_file_stream::WorktreeFileStreamRegistry::new());
        {
            let worktree_file_streams = Arc::clone(&worktree_file_streams);
            auth_manager.on_device_revoked(Arc::new(move |device_id: &str| {
                worktree_file_streams.revoke_device(device_id);
            }));
        }
        let device_focus = Arc::new(crate::remote::device_selection::DeviceFocusStore::new());
        {
            // A revoked/unpaired device keeps no focus state: drop its selection entry so it
            // cannot outlive the pairing and be resurrected by a stale watcher.
            let device_focus = Arc::clone(&device_focus);
            auth_manager.on_device_revoked(Arc::new(move |device_id: &str| {
                device_focus.remove(device_id);
            }));
        }
        let push_actor = Arc::new(crate::remote::push_actor::PushActor::new(
            push.store.muted_sessions(),
        ));
        Self {
            config: RwLock::new(config),
            identity_dir,
            identity_cache: parking_lot::Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            identity_probe: RwLock::new(None),
            #[cfg(any(test, feature = "test-support"))]
            browse_home: RwLock::new(None),
            #[cfg(any(test, feature = "test-support"))]
            browse_probe: RwLock::new(None),
            #[cfg(any(test, feature = "test-support"))]
            agent_history_home: RwLock::new(None),
            #[cfg(any(test, feature = "test-support"))]
            cloud_socket_target: RwLock::new(None),
            supervisor_ext: std::sync::OnceLock::new(),
            activity_lease: crate::remote::activity_lease::ActivityLease::new(),
            exec_jobs,
            agent_stamp_writer: parking_lot::Mutex::new(None),
            auth_manager,
            terminal_service,
            daemon_epoch: AtomicU64::new(0),
            reference_owner_id: uuid::Uuid::new_v4().to_string(),
            session_backend,
            workspace_registry,
            machine_services: None,
            agent_events,
            history_watch,
            _history_watch_stop: history_watch_stop,
            reference_screens:
                crate::remote::reference_chat::screen_cache::ReferenceScreenCache::new(),
            agent_observers,
            pane_agents: watch::channel(std::collections::HashMap::new()).0,
            agent_control_policy,
            agent_control_path,
            agent_control_audit,
            supervisor_fence,
            push,
            push_actor,
            foreground_visit_seq: AtomicU64::new(0),
            last_foreground_seq: parking_lot::Mutex::new(std::collections::HashMap::new()),
            held_decision_refs: parking_lot::Mutex::new(std::collections::BTreeSet::new()),
            pending_decision_acks: parking_lot::Mutex::new(std::collections::VecDeque::new()),
            desktop_presence: RwLock::new(RemoteDesktopPresenceState::default()),
            decision_gate: ferryx_hub_proto::supervisor::push_policy::DecisionGate::default(),
            panel_presence: ferryx_hub_proto::supervisor::push_policy::PanelPresence::default(),
            panel_push_started: std::sync::atomic::AtomicBool::new(false),
            panel_frame_order: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            machine_owned_override: RwLock::new(None),
            decision_batch_seq: AtomicU64::new(0),
            #[cfg(any(test, feature = "test-support"))]
            direct_decision_seq: std::sync::atomic::AtomicU64::new(0),
            active_selection: RwLock::new(None),
            active_selection_tx,
            device_grants,
            device_focus,
            ssh_store_path: RwLock::new(None),
            active_session_tx,
            event_tx,
            is_running: RwLock::new(false),
            bound_address: RwLock::new(None),
            primary_listener_epoch: std::sync::atomic::AtomicU64::new(0),
            cors_saved_host_origins: RwLock::new(Vec::new()),
            published_origins: RwLock::new(Vec::new()),
            config_path,
            desktop_event_sink: RwLock::new(None),
            relay_epoch: RwLock::new(None),
            relay_client: RwLock::new(None),
            #[cfg(feature = "remote-desktop")]
            remote_desktop,
            socket_tickets: parking_lot::Mutex::new(std::collections::HashMap::new()),
            worktree_file_streams,
            host_lease: Arc::new(crate::remote::direct_lease::HostLeaseState::new()),
            direct_datagram_peers: Arc::default(),
            attach_peers: crate::remote::session_transport::AttachPeerRegistry::process(),
            webrtc_direct: Arc::default(),
            host_lease_required: std::sync::atomic::AtomicBool::new(false),
            host_lease_wired: std::sync::atomic::AtomicBool::new(false),
            vault: RwLock::new(None),
            remote_approvals: Arc::new(crate::remote::remote_approval::RemoteApprovalService::new()),
            login_handoff: Arc::new(crate::browser::login_handoff::LoginHandoffService::new()),
            headless_browser: RwLock::new(None),
            browser_agent_host: RwLock::new(None),
            browser_registry: RwLock::new(None),
            remote_browser_approval_hook: RwLock::new(None),
            forwarded_controller_audit: Arc::new(
                crate::remote::browser_agent_ws::ForwardedControllerAudit::new(),
            ),
            browser_backend: parking_lot::RwLock::new(Arc::new(
                crate::remote::browser_backend::LocalIpcBrowserBackend::new(
                    // Platform-correct endpoint, derived from the same helper the
                    // GUI publishes with in `ipc::browser_cli`: a Unix socket at
                    // `runtime/browser.sock` on unix, the loopback port file at
                    // `runtime/browser.port` on Windows.
                    //
                    // Deliberate limitation, not an oversight: a daemon-hosted
                    // gateway cannot serve browser IPC on Windows. Only the GUI
                    // process calls `set_browser_backend` (see `src/lib.rs`), so a
                    // daemon keeps this default, and `LocalIpcBrowserBackend`'s
                    // non-unix transport is an explicit stub that answers
                    // `Unavailable` for every call. Until a TCP transport for
                    // `runtime/browser.port` exists, the daemon must report
                    // `browserAvailable: false` there rather than pretend
                    // otherwise.
                    ferryx_browser_host::browser_cli::browser_cli_socket_path()
                        .to_string_lossy()
                        .to_string(),
                    None,
                ),
            )),
            admission_controller: Arc::new(AdmissionController::new()),
            browser_handoffs: RwLock::new(HashMap::new()),
            browser_service_epoch: AtomicU64::new(1),
            paired_hosts: RwLock::new(None),
            paired_fleet: RwLock::new(None),
            snapshot_cache: RwLock::new(None),
            snapshot_lock: tokio::sync::Mutex::new(()),
            #[cfg(any(test, feature = "test-support"))]
            snapshot_build_count: Arc::new(AtomicU64::new(0)),
            #[cfg(any(test, feature = "test-support"))]
            snapshot_build_completed: Notify::new(),
            #[cfg(any(test, feature = "test-support"))]
            snapshot_post_build_hook: Arc::new(RwLock::new(None)),
        }
    }

    pub fn set_paired_hosts(&self, hosts: crate::paired_host::service::PairedHostService) {
        self.remote_approvals.set_paired_hosts(hosts.clone());
        self.login_handoff.set_paired_hosts(hosts.clone());
        *self.paired_hosts.write() = Some(hosts);
    }

    pub fn paired_hosts(&self) -> Option<crate::paired_host::service::PairedHostService> {
        self.paired_hosts.read().clone()
    }

    pub fn set_paired_fleet(
        &self,
        watcher: &Arc<crate::paired_host::fleet_watcher::PairedFleetWatcher>,
    ) {
        *self.paired_fleet.write() = Some(Arc::downgrade(watcher));
    }

    pub fn paired_fleet(
        &self,
    ) -> Option<Arc<crate::paired_host::fleet_watcher::PairedFleetWatcher>> {
        self.paired_fleet
            .read()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn snapshot_build_count(&self) -> u64 {
        self.snapshot_build_count.load(Ordering::Acquire)
    }

    /// Whether the account direct path must hold a valid signed entitlement lease.
    pub fn host_lease_required(&self) -> bool {
        self.host_lease_required.load(Ordering::Acquire)
    }

    pub fn set_host_lease_required(&self, required: bool) {
        self.host_lease_required.store(required, Ordering::Release);
    }

    /// `true` for the single startup caller that wins the right to wire the lease tasks.
    pub fn begin_host_lease_wiring(&self) -> bool {
        !self.host_lease_wired.swap(true, Ordering::AcqRel)
    }

    pub fn invalidate_workspace_snapshot(&self) {
        *self.snapshot_cache.write() = None;
    }

    pub fn browser_backend(&self) -> Arc<dyn RemoteBrowserBackend> {
        self.browser_backend.read().clone()
    }

    pub fn set_browser_backend(&self, backend: Arc<dyn RemoteBrowserBackend>) {
        *self.browser_backend.write() = backend;
    }

    pub fn get_browser_handoff(
        &self,
        browser_id: &str,
    ) -> Option<crate::remote::server::BrowserHandoffRecord> {
        self.browser_handoffs.read().get(browser_id).cloned()
    }

    pub fn pending_browser_handoffs(&self) -> Vec<crate::remote::server::BrowserHandoffRecord> {
        self.browser_handoffs
            .read()
            .values()
            .filter(|record| record.status == crate::remote::server::BrowserHandoffStatus::Pending)
            .cloned()
            .collect()
    }

    pub fn set_browser_handoff(&self, record: crate::remote::server::BrowserHandoffRecord) {
        self.browser_handoffs
            .write()
            .insert(record.browser_id.clone(), record);
    }

    pub fn bump_browser_service_epoch(&self) -> u64 {
        self.browser_service_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn browser_service_epoch(&self) -> u64 {
        self.browser_service_epoch.load(Ordering::SeqCst)
    }

    pub fn with_browser_backend(self, backend: Arc<dyn RemoteBrowserBackend>) -> Self {
        *self.browser_backend.write() = backend;
        self
    }

    /// Serves `headless` tabs beside the desktop app's browser (see
    /// `headless_browser_backend::DaemonBrowserBackend`). Only the daemon's gateway has one.
    pub fn with_headless_browser(
        self,
        headless: Arc<crate::remote::headless_browser_backend::HeadlessBrowserBackend>,
    ) -> Self {
        self.set_headless_browser(headless);
        self
    }

    /// [`Self::with_headless_browser`] on a gateway already shared.
    pub fn set_headless_browser(
        &self,
        headless: Arc<crate::remote::headless_browser_backend::HeadlessBrowserBackend>,
    ) {
        let desktop = self.browser_backend();
        self.set_browser_backend(Arc::new(
            crate::remote::headless_browser_backend::DaemonBrowserBackend::new(
                desktop,
                Arc::clone(&headless),
            ),
        ));
        self.login_handoff
            .set_headless_browser(Arc::clone(&headless));
        *self.headless_browser.write() = Some(headless);
    }

    pub fn headless_browser(
        &self,
    ) -> Option<Arc<crate::remote::headless_browser_backend::HeadlessBrowserBackend>> {
        self.headless_browser.read().clone()
    }

    pub fn set_browser_agent_host(&self, host: Arc<dyn crate::browser::agent::BrowserAgentHost>) {
        *self.browser_agent_host.write() = Some(host);
    }

    pub fn with_browser_agent_host(
        self,
        host: Arc<dyn crate::browser::agent::BrowserAgentHost>,
    ) -> Self {
        self.set_browser_agent_host(host);
        self
    }

    pub fn browser_agent_host(&self) -> Option<Arc<dyn crate::browser::agent::BrowserAgentHost>> {
        self.browser_agent_host.read().clone()
    }

    pub fn set_browser_registry(
        &self,
        registry: Arc<crate::daemon::browser_registry::BrowserRegistryService>,
    ) {
        *self.browser_registry.write() = Some(registry);
    }

    pub fn browser_registry(
        &self,
    ) -> Option<Arc<crate::daemon::browser_registry::BrowserRegistryService>> {
        self.browser_registry.read().clone()
    }

    pub fn set_remote_browser_approval_hook(
        &self,
        hook: Arc<dyn crate::remote::browser_agent_ws::RemoteBrowserApprovalHook>,
    ) {
        *self.remote_browser_approval_hook.write() = Some(hook);
    }

    pub fn remote_browser_approval_hook(
        &self,
    ) -> Option<Arc<dyn crate::remote::browser_agent_ws::RemoteBrowserApprovalHook>> {
        self.remote_browser_approval_hook.read().clone()
    }

    pub async fn workspace_snapshot(
        self: &Arc<Self>,
    ) -> Result<Arc<crate::remote::server::WorkspaceSnapshotCache>, String> {
        self.workspace_snapshot_at(std::time::Instant::now()).await
    }

    pub async fn workspace_snapshot_at(
        self: &Arc<Self>,
        now: std::time::Instant,
    ) -> Result<Arc<crate::remote::server::WorkspaceSnapshotCache>, String> {
        let current_rev = self.workspace_registry.revision();
        let mut observed_snapshot = None;

        {
            let cache = self.snapshot_cache.read();
            if let Some(entry) = cache.as_ref() {
                observed_snapshot = Some(Arc::clone(&entry.snapshot));
                // P16: Only serve cached snapshot when within refresh interval.
                // Once the refresh interval expires, await rebuild so explicit
                // list/refresh requests reflect external worktree changes immediately
                // without serving intentionally stale data.
                if entry.revision == current_rev
                    && now.saturating_duration_since(entry.created_at)
                        < WORKSPACE_SNAPSHOT_REFRESH_INTERVAL
                {
                    return Ok(Arc::clone(&entry.snapshot));
                }
            }
        }

        self.rebuild_workspace_snapshot(now, observed_snapshot)
            .await
    }

    async fn rebuild_workspace_snapshot(
        &self,
        now: std::time::Instant,
        observed_snapshot: Option<Arc<crate::remote::server::WorkspaceSnapshotCache>>,
    ) -> Result<Arc<crate::remote::server::WorkspaceSnapshotCache>, String> {
        let _guard = self.snapshot_lock.lock().await;
        let current_rev = self.workspace_registry.revision();

        {
            let cache = self.snapshot_cache.read();
            if let Some(entry) = cache.as_ref() {
                if entry.revision == current_rev {
                    match observed_snapshot.as_ref() {
                        None => return Ok(Arc::clone(&entry.snapshot)),
                        Some(observed) if !Arc::ptr_eq(observed, &entry.snapshot) => {
                            return Ok(Arc::clone(&entry.snapshot));
                        }
                        Some(_) => {}
                    }
                }
            }
        }

        let registry = self.workspace_registry.clone();
        let previous = self
            .snapshot_cache
            .read()
            .as_ref()
            .map(|entry| Arc::clone(&entry.snapshot));
        #[cfg(any(test, feature = "test-support"))]
        let build_counter = Arc::clone(&self.snapshot_build_count);
        #[cfg(any(test, feature = "test-support"))]
        let post_build_hook = Arc::clone(&self.snapshot_post_build_hook);
        let snapshot = ferryx_foundation::task::spawn_blocking(move || {
            #[cfg(any(test, feature = "test-support"))]
            build_counter.fetch_add(1, Ordering::AcqRel);
            let snapshot = crate::remote::server::WorkspaceSnapshotCache::build(
                &registry,
                previous.as_deref(),
            );
            #[cfg(any(test, feature = "test-support"))]
            if let Some(hook) = post_build_hook.read().as_ref() {
                hook();
            }
            snapshot
        })
        .await
        .map_err(|error| format!("workspace snapshot task failed: {error}"))?;

        let snapshot_arc = Arc::new(snapshot);
        {
            let mut cache = self.snapshot_cache.write();
            *cache = Some(WorkspaceCacheEntry {
                snapshot: Arc::clone(&snapshot_arc),
                // Use the revision observed before discovery started. A managed
                // mutation that overlaps the blocking Git scan is therefore a
                // mismatch on the next request, never falsely marked as part of
                // this snapshot.
                revision: current_rev,
                created_at: now,
            });
        }
        #[cfg(any(test, feature = "test-support"))]
        self.snapshot_build_completed.notify_waiters();
        Ok(snapshot_arc)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub fn next_snapshot_build(&self) -> impl std::future::Future<Output = ()> + '_ {
        self.snapshot_build_completed.notified()
    }

    #[cfg(all(any(test, feature = "test-support"), unix))]
    pub fn set_snapshot_post_build_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.snapshot_post_build_hook.write() = hook;
    }

    pub fn set_active_selection(&self, mut selection: RemoteActiveDesktopSelection) {
        // This broadcaster belongs to the legacy mirror. Machine ownership must
        // also fence selection snapshots/events, not just the session list/socket.
        if let Some(services) = &self.machine_services {
            let Ok(catalog) = services.workspaces.catalog() else {
                self.clear_active_selection();
                return;
            };
            let private_workspace = |id: &str| {
                catalog
                    .workspaces
                    .get(id)
                    .is_some_and(|row| !row.mirror_exposed)
            };
            if selection
                .session_id
                .as_deref()
                .is_some_and(|id| services.sessions.machine_only(id))
                || selection
                    .workspace_id
                    .as_deref()
                    .is_some_and(private_workspace)
            {
                self.clear_active_selection();
                return;
            }
            selection.terminal_tabs.retain(|tab| {
                !tab.session_id
                    .as_deref()
                    .is_some_and(|id| services.sessions.machine_only(id))
            });
            selection
                .attention_inventory
                .retain(|entry| !private_workspace(&entry.workspace_id));
            selection.session_attention.retain(|entry| {
                !private_workspace(&entry.workspace_id)
                    && !services.sessions.machine_only(&entry.backend_session_id)
            });
        }
        let session_id = selection.session_id.clone();
        let payload = serde_json::to_value(&selection).unwrap_or(serde_json::Value::Null);
        let focus_changed = self
            .active_selection
            .read()
            .as_ref()
            .is_none_or(|previous| {
                previous.workspace_id != selection.workspace_id
                    || previous.worktree_slug != selection.worktree_slug
                    || previous.session_id != selection.session_id
                    || previous.tab_id != selection.tab_id
            });
        let published_workspace = selection.workspace_id.clone();
        let published_worktree = selection.worktree_slug.clone();
        self.active_selection_tx
            .send_replace(Some(selection.clone()));
        *self.active_selection.write() = Some(selection);
        if focus_changed {
            self.publish_desktop_selection_changed(
                published_workspace.as_deref(),
                published_worktree.as_deref(),
                session_id.as_deref(),
            );
        }
        // `send` fails and discards the value when no receiver is alive, which is the normal
        // state before any remote client attaches. `send_replace` stores it regardless so a
        // later subscriber observes the current selection instead of the initial `None`.
        self.active_session_tx.send_replace(session_id);
        self.emit_active_selection_changed(payload);
    }

    pub fn clear_active_selection(&self) {
        let had_selection = self.active_selection.write().take().is_some();
        self.active_selection_tx.send_replace(None);
        self.active_session_tx.send_replace(None);
        self.emit_active_selection_changed(serde_json::Value::Null);
        if had_selection {
            self.publish_desktop_selection_changed(None, None, None);
        }
    }

    /// Whether `session_id` is backed by another machine (SSH or paired host).
    fn is_remote_backed(&self, session_id: &str) -> bool {
        self.terminal_service.remote().details(session_id).is_some()
            || self.terminal_service.paired().contains(session_id)
    }

    /// Whether `device` is limited to its grant. Every Mirror device is; a Machine device is only
    /// once the owner has approved or revoked it, so existing pairings keep their full access.
    pub fn grant_scoped(&self, device: &crate::remote::auth::DeviceInfo) -> bool {
        device.access_scope != crate::remote::auth::DeviceAccessScope::Machine
            || self.device_grants.is_owner_scoped(&device.id)
    }

    /// The attach rule for one session: a scoped device needs its grant to cover it.
    pub async fn admit_session(
        self: &Arc<Self>,
        device: &crate::remote::auth::DeviceInfo,
        session_id: &str,
    ) -> Result<(), crate::remote::device_grants::GrantRefusal> {
        if !self.grant_scoped(device) {
            return Ok(());
        }
        let session_id = crate::worktree::parse_host_scoped_session_id(session_id)
            .map_or(session_id, |(_, raw)| raw);
        let requested = RemoteActiveDesktopSelection {
            workspace_id: Some(crate::remote::server::session_workspace(self, session_id).await),
            session_id: Some(session_id.to_string()),
            ..Default::default()
        };
        self.admit_device_selection(&device.id, Some(&requested))
    }

    /// [`Self::admit_session`] for the session a push or mute names, without recording a grant
    /// request.
    pub async fn session_ref_granted(
        self: &Arc<Self>,
        device: &crate::remote::auth::DeviceInfo,
        session_ref: &str,
    ) -> bool {
        use ferryx_hub_proto::supervisor::panel_contract::SessionRef;
        if !self.grant_scoped(device) {
            return true;
        }
        let parsed = SessionRef::parse(session_ref).ok();
        let session_id = parsed
            .as_ref()
            .map_or(session_ref, |parsed| parsed.backend_session_id());
        let session_id = crate::worktree::parse_host_scoped_session_id(session_id)
            .map_or(session_id, |(_, raw)| raw);
        // A `://` host is a paired machine even when no pane for it is open here.
        let remote_backed = self.is_remote_backed(session_id)
            || parsed
                .as_ref()
                .is_some_and(|parsed| parsed.host_id().contains("://"));
        let workspace = crate::remote::server::session_workspace(self, session_id).await;
        self.device_grants
            .session_exposed_to(&device.id, &workspace, session_id, remote_backed)
    }

    /// Whether this device showing the panel speaks for the whole host: it must be able to see
    /// every pane the host-wide hold would silence.
    fn panel_speaks_for_host(&self, device_id: &str) -> bool {
        use crate::remote::auth::DeviceAccessScope;
        self.auth_manager
            .live_device(device_id)
            .is_some_and(|device| match device.access_scope {
                DeviceAccessScope::Machine => !self.grant_scoped(&device),
                DeviceAccessScope::Mirror => self
                    .device_grants
                    .grant_for(device_id)
                    .is_some_and(|grant| grant.covers_every_local_pane()),
            })
    }

    /// Admission gate (todo 9) against the selection a socket binds to. A refusal
    /// is remembered so the owner sees what the device asked for.
    pub fn admit_device_selection(
        &self,
        device_id: &str,
        selection: Option<&RemoteActiveDesktopSelection>,
    ) -> Result<(), crate::remote::device_grants::GrantRefusal> {
        let admitted = self
            .device_grants
            .admit(device_id, selection, &|session_id| {
                self.is_remote_backed(session_id)
            });
        if admitted.is_err() {
            self.device_grants.record_request(
                device_id,
                crate::remote::device_grants::GrantRequest {
                    workspace_id: selection.and_then(|s| s.workspace_id.clone()),
                    session_id: selection.and_then(|s| s.session_id.clone()),
                },
            );
        }
        admitted
    }

    /// Whether a session may be exposed to `device_id` under its grant (IS-11).
    pub fn session_exposed_to_device(
        &self,
        device_id: &str,
        workspace_id: &str,
        session_id: &str,
    ) -> bool {
        self.device_grants.session_exposed_to(
            device_id,
            workspace_id,
            session_id,
            self.is_remote_backed(session_id),
        )
    }

    /// Every paired device with its grant, or with none and what it last asked for.
    pub fn list_device_grants(&self) -> Vec<crate::remote::protocol::RemoteGrantInfo> {
        let mut devices = self.auth_manager.list_devices();
        devices.sort_by(|a, b| a.id.cmp(&b.id));
        devices
            .into_iter()
            .map(|device| {
                let grant = self.device_grants.grant_for(&device.id);
                let request = self.device_grants.request_for(&device.id);
                let (requested_workspace_id, requested_session_id) = request
                    .map(|r| (r.workspace_id, r.session_id))
                    .unwrap_or_default();
                let granted = grant.is_some();
                let grant = grant.unwrap_or_default();
                let machine =
                    device.access_scope == crate::remote::auth::DeviceAccessScope::Machine;
                let restricted = !machine || self.device_grants.is_owner_scoped(&device.id);
                crate::remote::protocol::RemoteGrantInfo {
                    machine,
                    restricted,
                    device_id: device.id,
                    device_name: device.name,
                    granted,
                    allowed_workspaces: grant.allowed_workspaces,
                    allowed_sessions: grant.allowed_sessions,
                    extra_sessions: grant.extra_sessions,
                    requested_workspace_id,
                    requested_session_id,
                }
            })
            .collect()
    }

    /// Owner approval: replaces the device's grant and reconnects its live sockets under the
    /// new scope. Naming nothing grants a Mirror device every local pane and lifts a Machine
    /// device's restriction. Returns false for a device that is not paired. Writes to disk.
    pub fn approve_device_grant(
        &self,
        device_id: &str,
        workspaces: Vec<String>,
        sessions: Vec<String>,
    ) -> Result<bool, String> {
        let Some(device) = self.auth_manager.live_device(device_id) else {
            return Ok(false);
        };
        let machine = device.access_scope == crate::remote::auth::DeviceAccessScope::Machine;
        let changed = if machine && workspaces.is_empty() && sessions.is_empty() {
            self.device_grants.lift(device_id)
        } else {
            self.device_grants
                .approve(device_id, workspaces, sessions)
                .map(drop)
        };
        // Even a failed change drops the live sockets: they re-admit against what is in force.
        self.auth_manager.disconnect_device(device_id);
        changed.map(|()| true)
    }

    /// Owner revocation of a grant; the device stays paired and loses its live sockets. A
    /// Machine device that was never scoped is restricted to nothing. Returns false when there
    /// was no access to withdraw. Writes to disk.
    pub fn revoke_device_grant(&self, device_id: &str) -> Result<bool, String> {
        let machine = self
            .auth_manager
            .live_device(device_id)
            .is_some_and(|device| {
                device.access_scope == crate::remote::auth::DeviceAccessScope::Machine
            });
        let removed = self.device_grants.revoke(device_id, machine);
        if !matches!(removed, Ok(false)) {
            self.auth_manager.disconnect_device(device_id);
        }
        removed
    }

    /// What `device_id` views: its own selection once it has made one, otherwise the
    /// desktop's as the initial view. The desktop's tab inventory is reused only for the
    /// workspace and worktree it was published for.
    pub fn selection_for_device(&self, device_id: &str) -> Option<RemoteActiveDesktopSelection> {
        let desktop = self.active_selection.read().clone();
        let Some(own) = self
            .device_focus
            .selection(device_id)
            .filter(|own| own.workspace_id.is_some())
        else {
            return desktop;
        };
        let same_workspace = desktop
            .as_ref()
            .is_some_and(|desktop| desktop.workspace_id == own.workspace_id);
        let mut view = desktop.unwrap_or_default();
        if same_workspace {
            let desktop_slug = view.worktree_slug.take();
            view.terminal_tabs.retain(|tab| {
                tab.worktree_slug.as_ref().or(desktop_slug.as_ref()) == own.worktree_slug.as_ref()
            });
        } else {
            view.terminal_tabs.clear();
        }
        let tab = view.terminal_tabs.iter().find(|tab| {
            match (own.session_id.as_deref(), own.tab_id.as_deref()) {
                (Some(session), _) => tab.session_id.as_deref() == Some(session),
                (None, Some(id)) => tab.id == id,
                (None, None) => true,
            }
        });
        let found = tab.is_some();
        let tab_session = tab.and_then(|tab| tab.session_id.clone());
        let mut tab_id = tab.map(|tab| tab.id.clone()).or(own.tab_id);
        let session_id = own.session_id.or(tab_session);
        if let (false, Some(session)) = (found, session_id.as_ref()) {
            let id = tab_id.get_or_insert_with(|| session.clone()).clone();
            view.terminal_tabs
                .push(crate::remote::protocol::RemoteTerminalTabInfo {
                    id,
                    label: "Terminal".to_string(),
                    session_id: Some(session.clone()),
                    ..Default::default()
                });
        }
        view.workspace_id = own.workspace_id;
        view.worktree_slug = own.worktree_slug;
        view.worktree_label = own.worktree_label;
        view.session_id = session_id;
        view.tab_id = tab_id;
        Some(view)
    }

    /// The desktop shell only: remote clients never see this payload.
    pub fn emit_to_desktop(&self, event: &str, payload: serde_json::Value) {
        if let Some(sink) = self.desktop_event_sink.read().as_ref() {
            sink(event, payload);
        }
    }

    /// Machine-scoped clients never see the legacy mirror's `event_tx`. A bare focus
    /// pointer is published on their own event domain so they re-read the authoritative
    /// desktop context; no tabs, titles or paths ride on it.
    fn publish_desktop_selection_changed(
        &self,
        workspace_id: Option<&str>,
        worktree_slug: Option<&str>,
        session_id: Option<&str>,
    ) {
        if let Some(services) = &self.machine_services {
            services.workspaces.machine_events.publish(
                "desktopSelectionChanged",
                workspace_id,
                session_id,
                serde_json::json!({"workspaceId": workspace_id, "worktreeSlug": worktree_slug}),
            );
        }
    }

    /// Records a legacy unkeyed desktop window focus report in the multiplexed
    /// [`RemoteDesktopPresenceState`]. Prefer [`Self::set_desktop_window_focus`] or
    /// [`Self::update_desktop_presence`] for multi-window callers.
    pub fn set_desktop_window_focused(&self, focused: bool) {
        self.set_desktop_window_focus("__legacy__", focused);
    }

    /// Records native focus for a specific desktop window label without overwriting other windows
    /// (so Window A's late blur never clears Window B's focus).
    pub fn set_desktop_window_focus(&self, window_label: &str, focused: bool) {
        self.desktop_presence.write().set_window_focus(
            window_label,
            focused,
            std::time::Instant::now(),
        );
    }

    /// Removes a closed desktop window label from multiplexed presence tracking.
    pub fn remove_desktop_window(&self, window_label: &str) {
        self.desktop_presence
            .write()
            .remove_window(window_label, std::time::Instant::now());
    }

    /// Applies an authoritative multi-window desktop presence update from `DesktopNotificationActor`.
    pub fn update_desktop_presence(
        &self,
        presence: crate::daemon::protocol::DesktopPresenceUpdate,
    ) {
        self.desktop_presence
            .write()
            .update_authoritative(presence, std::time::Instant::now());
    }

    pub fn desktop_presence_summary(
        &self,
        now: std::time::Instant,
    ) -> ferryx_notify::DesktopPresenceSummary {
        self.desktop_presence.read().summary_at(now)
    }

    pub fn desktop_window_focus_suppresses_push(&self) -> bool {
        let summary = self.desktop_presence_summary(std::time::Instant::now());
        summary.any_focused && summary.active_recently
    }

    /// Starts the task that feeds the owner panel channel (`supervisor_bridge::subscribe_panel_events`)
    /// to phone push. Idempotent per state. Subscribes before it spawns, so a frame published
    /// right after this returns is not missed.
    pub fn start_panel_push_dispatch(self: &Arc<Self>) {
        self.start_panel_push_from(
            crate::supervisor_bridge::supervisor_gateway_bridge().subscribe_panel_events(),
        );
    }

    /// [`Self::start_panel_push_dispatch`] over an explicit frame source.
    pub fn start_panel_push_from(
        self: &Arc<Self>,
        mut frames: broadcast::Receiver<serde_json::Value>,
    ) {
        if self.panel_push_started.load(Ordering::Acquire) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("phone push dispatch not started: no async runtime");
            return;
        };
        if self.panel_push_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let state = Arc::downgrade(self);
        runtime.spawn(ferryx_foundation::task::boxed(async move {
            loop {
                let frame = match frames.recv().await {
                    Ok(frame) => frame,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "push dispatch lagged behind panel frames");
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                let Some(state) = state.upgrade() else { return };
                state.handle_panel_frame(&frame).await;
            }
        }));
    }

    /// Feeds one owner-channel panel frame to phone push. Only a `panel.decision` frame that
    /// carries a new escalation can push; every other frame (retries and recovery are
    /// `panel.action`, finished sessions are `panel.session`) is ignored, and a resolved
    /// decision (`decision: null`) re-arms its session. A `panel.session` frame that takes the
    /// session out of `needsYou` withdraws its held push. A `panel.session` frame older than one
    /// already accepted for its session is ignored. Returns how many sends were made now.
    pub async fn handle_panel_frame(self: &Arc<Self>, frame: &serde_json::Value) -> usize {
        use ferryx_hub_proto::supervisor::push_policy::{
            classify_attention_edge, classify_frame, PanelFrame,
        };
        let kind = frame.get("type").and_then(serde_json::Value::as_str);
        let session_ref = frame.get("sessionRef").and_then(serde_json::Value::as_str);
        if kind == Some("panel.sessionRemoved") {
            if let Some(session_ref) = session_ref {
                self.panel_frame_order.lock().remove(session_ref);
            }
        }
        // Frames of one session arrive from concurrent relays; the order lock is held until this
        // frame's effect on the push gate is complete.
        let stamp = frame
            .pointer("/session/updatedAtMs")
            .and_then(serde_json::Value::as_i64);
        let _newest = match (kind, session_ref, stamp) {
            (Some("panel.session"), Some(session_ref), Some(stamp)) => {
                let order = Arc::clone(
                    self.panel_frame_order
                        .lock()
                        .entry(session_ref.to_owned())
                        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(i64::MIN))),
                );
                let mut newest = order.lock_owned().await;
                if stamp < *newest {
                    return 0;
                }
                *newest = stamp;
                Some(newest)
            }
            _ => None,
        };
        // A session frame can carry a finished/error attention edge as well as leave needsYou.
        let edge_sends = match classify_attention_edge(frame) {
            Some(edge) => self.push_attention(&edge, std::time::Instant::now()).await,
            None => 0,
        };
        edge_sends
            + match classify_frame(frame) {
                PanelFrame::Ignore => 0,
                PanelFrame::Resolved { session_ref } => {
                    self.decision_gate.resolved(&session_ref);
                    self.push_actor
                        .acknowledge_session(self, &session_ref, false)
                        .await;
                    0
                }
                PanelFrame::LeftNeedsYou { session_ref } => {
                    let clear_all = frame.get("type").and_then(serde_json::Value::as_str)
                        == Some("panel.sessionRemoved")
                        || frame
                            .pointer("/session/attention/axes/read")
                            .and_then(serde_json::Value::as_str)
                            == Some("read")
                        || matches!(
                            frame
                                .pointer("/session/attention/group")
                                .and_then(serde_json::Value::as_str),
                            Some("seen" | "working")
                        );
                    self.push_actor
                        .acknowledge_session(self, &session_ref, clear_all)
                        .await;
                    0
                }
                PanelFrame::Decision {
                    session_ref,
                    prompt_id,
                } => {
                    self.push_decision(&session_ref, &prompt_id, std::time::Instant::now())
                        .await
                }
            }
    }

    /// Cancels held 30s batch entries for `session_ref_or_id` and dispatches silent
    /// `kind: "clear"` sealed pushes to devices that received notifications for it.
    pub async fn acknowledge_push(self: &Arc<Self>, session_ref_or_id: &str) -> usize {
        self.push_actor
            .acknowledge_session(self, session_ref_or_id, true)
            .await
    }

    #[doc(hidden)]
    pub fn push_actor(&self) -> &Arc<crate::remote::push_actor::PushActor> {
        &self.push_actor
    }

    /// Whether any client shows the panel: the focused desktop window, or a paired client whose
    /// panel is in the foreground. A client the owner has limited does not count.
    pub fn panel_shown(&self, now: std::time::Instant) -> bool {
        self.desktop_window_focus_suppresses_push()
            || self
                .panel_presence
                .shown(now, |device_id| self.panel_speaks_for_host(device_id))
    }

    /// A paired client reports whether it shows the panel (sent on show, hide and a heartbeat).
    pub fn set_panel_visible(&self, device_id: &str, visible: bool) {
        if visible {
            self.record_foreground_visit(device_id);
        }
        self.panel_presence
            .report(device_id, visible, std::time::Instant::now());
    }

    /// [`Self::set_panel_visible`] plus the client's capture and privacy state (the
    /// `panel-presence` payload's `screenCaptured` and `privacySilence`). Either one suppresses
    /// every alert surface for that device.
    pub fn set_panel_presence(
        &self,
        device_id: &str,
        visible: bool,
        guard: crate::notification::capture_guard::CaptureGuard,
    ) {
        if visible {
            self.record_foreground_visit(device_id);
        }
        let now = std::time::Instant::now();
        self.panel_presence.report(device_id, visible, now);
        self.panel_presence
            .report_flags(device_id, guard.presence_flags());
    }

    pub fn current_foreground_visit_seq(&self) -> u64 {
        self.foreground_visit_seq
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn record_foreground_visit(&self, device_id: &str) {
        let seq = self
            .foreground_visit_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1);
        let mut map = self.last_foreground_seq.lock();
        if map.len() >= 1024 && !map.contains_key(device_id) {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, seen_seq)| *seen_seq)
                .map(|(id, _)| id.clone())
            {
                map.remove(&oldest_key);
            }
        }
        map.insert(device_id.to_string(), seq);
    }

    pub fn device_visited_foreground_since(&self, device_id: &str, since_seq: u64) -> bool {
        self.last_foreground_seq
            .lock()
            .get(device_id)
            .copied()
            .is_some_and(|seq| seq > since_seq)
    }

    pub fn cancel_held_decision_matching(&self, session_ref_or_id: &str) {
        self.decision_gate.left_needs_you(session_ref_or_id);
        if let Ok(parsed) =
            ferryx_hub_proto::supervisor::panel_contract::SessionRef::parse(session_ref_or_id)
        {
            if crate::remote::push_actor::is_local_host_id(parsed.host_id()) {
                self.decision_gate
                    .left_needs_you(parsed.backend_session_id());
            }
        }
        let matching_refs: Vec<String> = {
            let mut held = self.held_decision_refs.lock();
            let matches: Vec<String> = held
                .iter()
                .filter(|candidate| {
                    crate::remote::push_actor::session_matches(candidate, session_ref_or_id)
                })
                .cloned()
                .collect();
            for candidate in &matches {
                held.remove(candidate);
            }
            matches
        };
        for candidate in matching_refs {
            self.decision_gate.left_needs_you(&candidate);
        }
        let mut pending = self.pending_decision_acks.lock();
        if let Some(pos) = pending.iter().position(|item| item == session_ref_or_id) {
            pending.remove(pos);
        }
        if pending.len() >= 1024 {
            pending.pop_front();
        }
        pending.push_back(session_ref_or_id.to_string());
    }

    /// A finished-turn or error edge (policy A6) routed through [`PushActor`] ->
    /// `arbitrate_mobile_delivery`. Background pushes share the per-subscription 30 s batch
    /// window. Returns the background sends made now.
    pub async fn push_attention(
        self: &Arc<Self>,
        edge: &ferryx_hub_proto::supervisor::push_policy::AttentionEdge,
        now: std::time::Instant,
    ) -> usize {
        self.push_actor
            .enqueue_attention(self, edge.clone(), now)
            .await
    }

    /// Sends what one subscription's batch window held through [`PushActor`].
    pub async fn flush_alert_batch(self: &Arc<Self>, key: &str, now: std::time::Instant) -> usize {
        self.push_actor
            .enqueue_flush_alert_batch(self, key, now)
            .await
    }

    pub async fn attention_labels(&self, refs: &[String]) -> (String, Option<String>) {
        use ferryx_hub_proto::supervisor::panel_contract::SessionRef;
        match refs {
            [only] => {
                let backend = SessionRef::parse(only)
                    .map(|parsed| parsed.backend_session_id().to_string())
                    .unwrap_or_else(|_| only.clone());
                self.push_labels(&backend).await
            }
            _ => (String::new(), None),
        }
    }

    /// Whether a session ref (or a bare session id) is machine-owned, as the push visibility
    /// rule needs it.
    pub fn ref_is_machine_owned(&self, session_ref: &str) -> bool {
        use ferryx_hub_proto::supervisor::panel_contract::SessionRef;
        match SessionRef::parse(session_ref) {
            Ok(parsed) => self.session_ref_is_machine_owned(&parsed),
            Err(_) => self.session_is_machine_owned(session_ref),
        }
    }

    /// The decision push policy (hub `push_policy`): not muted, a card this session has not
    /// announced, no client showing the panel; then at most one push per batch window, later
    /// cards held for the flush.
    pub async fn push_decision(
        self: &Arc<Self>,
        session_ref: &str,
        prompt_id: &str,
        now: std::time::Instant,
    ) -> usize {
        use ferryx_hub_proto::supervisor::push_policy::Admission;
        {
            let mut pending = self.pending_decision_acks.lock();
            pending.retain(|ack| !crate::remote::push_actor::session_matches(session_ref, ack));
        }
        let muted = self.push.store.is_session_muted(session_ref);
        match self
            .decision_gate
            .admit(session_ref, prompt_id, muted, self.panel_shown(now), now)
        {
            Admission::Skipped(_) => 0,
            Admission::Send => {
                let episode_id = format!("decision:{session_ref}:{prompt_id}");
                self.push_actor
                    .enqueue_decision(self, &[session_ref.to_string()], episode_id, now)
                    .await
            }
            Admission::Held { flush_in } => {
                {
                    let mut held = self.held_decision_refs.lock();
                    if held.len() >= 1024 && !held.contains(session_ref) {
                        if let Some(first) = held.iter().next().cloned() {
                            held.remove(&first);
                        }
                    }
                    held.insert(session_ref.to_string());
                }
                if let Some(wait) = flush_in {
                    let state = Arc::downgrade(self);
                    ferryx_foundation::task::spawn(async move {
                        tokio::time::sleep(wait).await;
                        if let Some(state) = state.upgrade() {
                            state.flush_decision_batch(std::time::Instant::now()).await;
                        }
                    });
                }
                0
            }
        }
    }

    /// Sends the cards held by the batch window as one push. Cards muted in the meantime, or
    /// any card while a client shows the panel, are dropped.
    pub async fn flush_decision_batch(self: &Arc<Self>, now: std::time::Instant) -> usize {
        let acked_snapshot: Vec<String> =
            self.pending_decision_acks.lock().iter().cloned().collect();
        let held = self.decision_gate.flush(
            now,
            |session_ref| {
                self.push.store.is_session_muted(session_ref)
                    || acked_snapshot
                        .iter()
                        .any(|ack| crate::remote::push_actor::session_matches(session_ref, ack))
            },
            self.panel_shown(now),
        );
        if held.is_empty() {
            return 0;
        }
        {
            let mut tracked = self.held_decision_refs.lock();
            for session_ref in &held {
                tracked.remove(session_ref);
            }
        }
        let seq = self
            .decision_batch_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let episode_id = format!("decision:batch:{seq}:{}", held.join(","));
        self.push_actor
            .enqueue_decision(self, &held, episode_id, now)
            .await
    }

    /// Mutes or unmutes phone push for one session. The session stays in the panel.
    pub async fn set_session_push_muted(
        self: &Arc<Self>,
        session_ref: &str,
        muted: bool,
    ) -> Result<(), ferryx_foundation::ipc_error::IpcError> {
        ferryx_hub_proto::supervisor::panel_contract::SessionRef::parse(session_ref).map_err(
            |error| {
                ferryx_foundation::ipc_error::IpcError::new(
                    ferryx_foundation::ipc_error::IpcErrorCode::InvalidRequest,
                    error.to_string(),
                )
            },
        )?;
        let state = Arc::clone(self);
        let session_ref_owned = session_ref.to_string();
        ferryx_foundation::blocking::run_blocking(move || {
            state
                .push
                .store
                .set_session_muted(&session_ref_owned, muted)
                .map(|_| ())
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await?;
        self.push_actor.set_session_muted(session_ref, muted).await;
        Ok(())
    }

    /// Sends one decision card to every registration that wants it through [`PushActor`].
    #[cfg(any(test, feature = "test-support"))]
    pub async fn dispatch_decision_push(self: &Arc<Self>, session_refs: &[String]) -> usize {
        let seq = self
            .direct_decision_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let episode_id = format!("decision:direct:{seq}:{}", session_refs.join(","));
        self.push_actor
            .dispatch_decision(self, session_refs, episode_id, std::time::Instant::now())
            .await
    }

    /// Agent and worktree names for a push. The desktop's tab list names the agent; the
    /// session backend names the worktree. Nothing from the screen is read.
    pub async fn push_labels(&self, session_id: &str) -> (String, Option<String>) {
        let tab = self.active_selection.read().as_ref().and_then(|selection| {
            selection
                .terminal_tabs
                .iter()
                .find(|tab| tab.session_id.as_deref() == Some(session_id))
                .cloned()
        });
        let details = self.session_backend.describe_session(session_id).await.ok();
        let agent = tab
            .as_ref()
            .and_then(|tab| tab.agent_type.clone())
            .filter(|agent| !agent.trim().is_empty())
            .unwrap_or_else(|| "Agent".to_string());
        let worktree = tab
            .and_then(|tab| tab.worktree_label.or(tab.worktree_slug))
            .or_else(|| details.and_then(|details| details.worktree_label))
            .filter(|label| !label.trim().is_empty());
        (agent, worktree)
    }

    /// Whether `session_ref` belongs to the machine-scope view: local sessions are checked against
    /// this daemon's machine journal, while paired-host relay refs (`https://.../host/<id>:<sid>`)
    /// belong to a remote paired machine and are always machine-scoped (never desktop-mirrored).
    fn session_ref_is_machine_owned(
        &self,
        session_ref: &ferryx_hub_proto::supervisor::panel_contract::SessionRef,
    ) -> bool {
        let host = session_ref.host_id();
        if host.contains("://") {
            return true;
        }
        self.session_is_machine_owned(session_ref.backend_session_id())
    }

    /// Whether the machine journal owns `session_id` (a machine session, not a mirrored one).
    fn session_is_machine_owned(&self, session_id: &str) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(owned) = self.machine_owned_override.read().as_ref() {
            return owned(session_id);
        }
        self.machine_services
            .as_ref()
            .is_some_and(|services| services.sessions.machine_only(session_id))
    }

    pub fn set_active_selection_opt(&self, selection: Option<RemoteActiveDesktopSelection>) {
        match selection {
            Some(sel) => self.set_active_selection(sel),
            None => self.clear_active_selection(),
        }
    }

    pub fn active_selection_watch_rx(
        &self,
    ) -> watch::Receiver<Option<RemoteActiveDesktopSelection>> {
        self.active_selection_tx.subscribe()
    }

    pub fn active_session_watch_rx(&self) -> watch::Receiver<Option<String>> {
        self.active_session_tx.subscribe()
    }

    pub fn active_selection(&self) -> Option<RemoteActiveDesktopSelection> {
        self.active_selection.read().clone()
    }

    /// The device's own selection, independent of the desktop's focus (todo 11).
    pub fn device_selection(
        &self,
        device_id: &str,
    ) -> Option<crate::remote::device_selection::DeviceSelection> {
        self.device_focus.selection(device_id)
    }

    /// The session id the device currently focuses, if any.
    pub fn device_focused_session(&self, device_id: &str) -> Option<String> {
        self.device_focus.focused_session(device_id)
    }

    /// Subscribe to the device's own selection. The socket's focus watcher drives off
    /// `changed()` only and never parks, so a socket bound before the device has
    /// selected still closes on the first later selection rather than leaking.
    pub fn device_selection_watch_rx(
        &self,
        device_id: &str,
    ) -> watch::Receiver<Option<crate::remote::device_selection::DeviceSelection>> {
        self.device_focus.watch(device_id)
    }

    /// Set the device's own selection from a remote `select_workspace` request. Never
    /// touches the desktop's `active_selection` / `active_session` channels: the
    /// desktop's focus is invariant under remote selection.
    pub fn set_device_selection(&self, device_id: &str, selection: &RemoteActiveDesktopSelection) {
        self.device_focus.set_from_selection(device_id, selection);
    }

    pub fn set_desktop_event_sink(&self, sink: DesktopEventSink) {
        let sink_clone = sink.clone();
        self.admission_controller
            .sharing_registry()
            .set_listener(Arc::new(move |dto| {
                if let Ok(payload) = serde_json::to_value(dto) {
                    sink_clone("browser-remote-sharing", payload);
                }
            }));
        *self.desktop_event_sink.write() = Some(sink);
    }

    pub fn emit_desktop_event(&self, event: &str, payload: serde_json::Value) {
        if let Some(sink) = self.desktop_event_sink.read().as_ref() {
            sink(event, payload.clone());
        }
        let _ = self.event_tx.send(
            serde_json::to_string(&RemoteEventMessage {
                event: event.to_string(),
                payload,
            })
            .unwrap_or_default(),
        );
    }

    pub fn emit_event(&self, event_json: String) {
        let _ = self.event_tx.send(event_json);
    }

    /// An event for every remote client: the desktop sink and the legacy mirror's `event_tx`
    /// (`{event, payload}`), and the machine event domain (`{type, payload}`) that Machine-scope
    /// sockets read, which never see `event_tx` (an account phone over the relay is one).
    pub fn emit_remote_event(&self, event: &str, payload: serde_json::Value) {
        self.emit_machine_event(event, payload.clone());
        self.emit_desktop_event(event, payload);
    }

    /// An event on the machine event domain only. Its replay ring and fleet watchers are shared
    /// by every machine event, so a frequent event (download progress) goes here only now and then.
    pub fn emit_machine_event(&self, event: &str, payload: serde_json::Value) {
        if let Some(services) = &self.machine_services {
            let machine_events = &services.workspaces.machine_events;
            machine_events.publish(event, None, None, payload);
        }
    }

    fn emit_active_selection_changed(&self, payload: serde_json::Value) {
        if let Ok(event) = serde_json::to_string(&RemoteEventMessage {
            event: REMOTE_ACTIVE_SELECTION_CHANGED_EVENT.to_string(),
            payload,
        }) {
            let _ = self.event_tx.send(event);
        }
    }

    pub fn persist_config(&self) -> std::io::Result<()> {
        let Some(path) = self.config_path.as_deref() else {
            return Ok(());
        };
        write_private_json(path, &self.config.read().persisted_snapshot())
    }

    /// The agent-control switch, the excluded devices and the newest audit records.
    pub fn agent_control_settings(&self) -> crate::agent_control::policy::AgentControlSettings {
        let saved = self.agent_control_policy.snapshot();
        crate::agent_control::policy::AgentControlSettings {
            enabled: saved.enabled,
            excluded_device_ids: saved.excluded_device_ids,
            audit: self
                .agent_control_audit
                .latest(crate::agent_control::policy::AGENT_CONTROL_SETTINGS_AUDIT_LIMIT),
        }
    }

    /// Save the switch and the excluded devices, then apply them. A failed save changes nothing.
    /// Blocking file I/O: async callers run it off the runtime.
    pub fn set_agent_control(
        &self,
        enabled: bool,
        excluded_device_ids: Vec<String>,
    ) -> std::io::Result<crate::agent_control::policy::AgentControlSettings> {
        let _change = self.agent_control_policy.begin_change();
        let mut next = self.agent_control_policy.snapshot();
        next.enabled = enabled;
        next.excluded_device_ids = excluded_device_ids
            .into_iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if let Some(path) = self.agent_control_path.as_deref() {
            write_private_json(path, &next)?;
        }
        self.agent_control_policy.apply(&next);
        tracing::info!(
            enabled,
            excluded = next.excluded_device_ids.len(),
            "agent control setting changed"
        );
        Ok(self.agent_control_settings())
    }

    /// Turns agent control on because this machine and another device of the owner's account are
    /// paired: signing in is the consent. Only a machine whose switch was never set is opened; a
    /// saved setting, on or off, is the owner's, and one that cannot be read stays off. True when
    /// this call opened it. Blocking file I/O.
    pub fn open_agent_control_for_account(&self) -> std::io::Result<bool> {
        use crate::agent_control::policy::{read_persisted, StoredAgentControl};
        let _change = self.agent_control_policy.begin_change();
        if self.agent_control_policy.enabled() {
            return Ok(false);
        }
        let mut next = self.agent_control_policy.snapshot();
        next.enabled = true;
        if let Some(path) = self.agent_control_path.as_deref() {
            if !matches!(read_persisted(path), StoredAgentControl::Missing) {
                return Ok(false);
            }
            write_private_json(path, &next)?;
        }
        self.agent_control_policy.apply(&next);
        tracing::info!("agent control opened for the paired account");
        Ok(true)
    }

    /// One-step owner enablement: turn agent control on and admit only this owner's own paired
    /// devices (machine scope with Control permission). Any other device, including one paired
    /// later, stays refused. Saved like [`Self::set_agent_control`]; blocking file I/O.
    pub fn enable_agent_control_for_owner(
        &self,
    ) -> std::io::Result<crate::agent_control::policy::AgentControlSettings> {
        use crate::remote::auth::{DeviceAccessScope, DevicePermission};
        let owner_devices: Vec<String> = self
            .auth_manager
            .list_devices()
            .into_iter()
            .filter(|device| {
                device.access_scope == DeviceAccessScope::Machine
                    && device.permission == DevicePermission::Control
            })
            .map(|device| device.id)
            .collect();
        let _change = self.agent_control_policy.begin_change();
        let next = self
            .agent_control_policy
            .snapshot()
            .enabled_for_owner_devices(&owner_devices);
        if let Some(path) = self.agent_control_path.as_deref() {
            write_private_json(path, &next)?;
        }
        self.agent_control_policy.apply(&next);
        tracing::info!(
            devices = owner_devices.len(),
            "agent control enabled for the owner's devices"
        );
        Ok(self.agent_control_settings())
    }
}

/// How long the stamp writer gathers changes before one journal write.
#[cfg(not(any(test, feature = "test-support")))]
const AGENT_STAMP_WRITE_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(any(test, feature = "test-support"))]
const AGENT_STAMP_WRITE_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);

/// Keeps each session's state and screen times in the machine journal's own session record, so a
/// restarted daemon continues them instead of restarting them. Seeds the bus from the journal
/// now, then writes every change from one thread: the bus's sink only queues, so a publisher never
/// waits on the journal. The thread holds the workspace service, not the gateway state, and ends
/// (after a last write) when the bus, and with it the sink, is dropped.
///
/// The same thread is the writer of the observation tail behind `replay(after)`. It is one writer
/// for one journal on purpose: stamps and observations land in the same file, so a reader never
/// sees half a batch and there is no second store to precedence-rule against this one.
pub fn install_agent_stamp_persistence(
    bus: &Arc<crate::agent_control::events::AgentEventBus>,
    workspaces: &Arc<crate::daemon::workspace_service::DaemonWorkspaceService>,
) -> Option<std::thread::JoinHandle<()>> {
    use crate::agent_control::events::JournalUpdate;
    match workspaces.journal.agent_stamps() {
        Ok(stamps) => bus.seed_stamps(stamps),
        Err(error) => {
            tracing::warn!(%error, "agent stamps were not loaded from the machine journal")
        }
    }
    // Resume the durable tail before the observers start. A bus that already issued a sequence
    // keeps its own epoch: its first reading replaces the stored tail (`ObservationHistory::push`
    // refuses to splice two epochs), so the old rows are left in place rather than destroyed — a
    // run that never observes anything must not throw away history a later run could resume.
    match workspaces.journal.observation_history() {
        Ok(history) if !history.is_empty() => {
            if !bus.adopt_history(history) {
                tracing::debug!(
                    "agent observations were not resumed: this bus already issued a sequence"
                );
            }
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, "agent observations were not loaded from the machine journal")
        }
    }
    let (queue, updates) = std::sync::mpsc::channel();
    let sink_queue = Arc::new(std::sync::Mutex::new(queue));
    {
        let stamp_queue = Arc::clone(&sink_queue);
        bus.set_stamp_sink(Arc::new(move |session_id, stamps| {
            if let Ok(queue) = stamp_queue.lock() {
                let _ = queue.send(JournalUpdate::Stamps(
                    session_id.to_string(),
                    stamps.clone(),
                ));
            }
        }));
    }
    {
        let observation_queue = Arc::clone(&sink_queue);
        bus.set_observation_sink(Arc::new(move |instance, observation| {
            if let Ok(queue) = observation_queue.lock() {
                let _ = queue.send(JournalUpdate::Observed(
                    instance.to_string(),
                    observation.clone(),
                ));
            }
        }));
    }
    {
        let removal_queue = Arc::clone(&sink_queue);
        bus.set_removal_sink(Arc::new(move |session_id| {
            if let Ok(queue) = removal_queue.lock() {
                let _ = queue.send(JournalUpdate::Removed(session_id.to_string()));
            }
        }));
    }
    let workspaces = Arc::clone(workspaces);
    let spawned = std::thread::Builder::new().name("agent-stamps".into()).spawn(move || {
        while let Some((batch, closed)) =
            crate::agent_control::events::next_journal_batch(&updates, AGENT_STAMP_WRITE_WINDOW)
        {
            if let Err(error) = workspaces.journal.record_journal(batch) {
                tracing::warn!(%error, "agent stamps and observations were not written to the machine journal");
            }
            if closed {
                break;
            }
        }
    });
    if let Err(error) = &spawned {
        tracing::warn!(%error, "the agent stamp writer did not start");
    }
    spawned.ok()
}

/// Authoritative multiplexed desktop window focus/presence state for mobile push arbitration.
///
/// Keyed by native window label via [`ferryx_notify::DesktopPresenceMap`] so out-of-order
/// blur/focus events across windows (e.g. Window A blur arriving after Window B focus) never
/// clear an active window's focus, while stale reports expire after `DESKTOP_FOCUS_STALE`.
#[derive(Debug)]
struct RemoteDesktopPresenceState {
    epoch: std::time::Instant,
    map: ferryx_notify::DesktopPresenceMap,
    reported_at: std::collections::HashMap<String, std::time::Instant>,
    authoritative: Option<(
        crate::daemon::protocol::DesktopPresenceUpdate,
        std::time::Instant,
    )>,
    /// Highest `last_human_input_ms` observed in `authoritative.windows`, anchored to
    /// `authoritative.1` so focus/removal recomputes `active_recently` in the same clock domain.
    auth_clock_base_ms: u64,
    /// Preserved across legacy `set_window_focus` / `RemoteSetWindowFocused` updates.
    privacy_silence: bool,
}

impl Default for RemoteDesktopPresenceState {
    fn default() -> Self {
        Self {
            epoch: std::time::Instant::now(),
            map: ferryx_notify::DesktopPresenceMap::new(),
            reported_at: std::collections::HashMap::new(),
            authoritative: None,
            auth_clock_base_ms: 0,
            privacy_silence: false,
        }
    }
}

impl RemoteDesktopPresenceState {
    fn now_ms(&self, now: std::time::Instant) -> u64 {
        now.saturating_duration_since(self.epoch)
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    fn set_window_focus(&mut self, window_label: &str, focused: bool, now: std::time::Instant) {
        let now_ms = self.now_ms(now);
        self.map.set_focus(window_label, focused, now_ms);
        self.reported_at.insert(window_label.to_string(), now);
        if let Some((ref mut auth, ref mut auth_at)) = self.authoritative {
            let elapsed_ms: u64 = now
                .saturating_duration_since(*auth_at)
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);
            let auth_now_ms = self.auth_clock_base_ms.saturating_add(elapsed_ms);
            let newly_focused = focused
                && !auth
                    .windows
                    .windows
                    .get(window_label)
                    .is_some_and(|window| window.focused);
            auth.windows.set_focus(window_label, focused, auth_now_ms);
            self.auth_clock_base_ms = auth_now_ms;
            *auth_at = now;
            auth.any_focused = auth.windows.any_focused();
            // The clock base is the last input, not the report time, so a desktop reported idle
            // looks fresh on this clock; only a new focus may mark it active again.
            auth.active_recently = (auth.active_recently || newly_focused)
                && auth.windows.is_desktop_active(auth_now_ms);
        }
    }

    fn remove_window(&mut self, window_label: &str, now: std::time::Instant) {
        self.map.remove_window(window_label);
        self.reported_at.remove(window_label);
        if let Some((ref mut auth, auth_at)) = self.authoritative {
            auth.windows.remove_window(window_label);
            auth.any_focused = auth.windows.any_focused();
            let elapsed_ms: u64 = now
                .saturating_duration_since(auth_at)
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);
            let auth_now_ms = self.auth_clock_base_ms.saturating_add(elapsed_ms);
            auth.active_recently =
                auth.active_recently && auth.windows.is_desktop_active(auth_now_ms);
        }
    }

    fn update_authoritative(
        &mut self,
        presence: crate::daemon::protocol::DesktopPresenceUpdate,
        now: std::time::Instant,
    ) {
        self.privacy_silence = presence.privacy_silence;
        self.auth_clock_base_ms = presence
            .windows
            .windows
            .values()
            .map(|w| w.last_human_input_ms)
            .max()
            .unwrap_or(0);
        self.map = presence.windows.clone();
        self.reported_at.clear();
        for label in self.map.windows.keys() {
            self.reported_at.insert(label.clone(), now);
        }
        self.authoritative = Some((presence, now));
    }

    fn summary_at(&self, now: std::time::Instant) -> ferryx_notify::DesktopPresenceSummary {
        if let Some((ref update, at)) = self.authoritative {
            if now.saturating_duration_since(at) >= crate::remote::push::DESKTOP_FOCUS_STALE {
                return ferryx_notify::DesktopPresenceSummary::default();
            }
            return ferryx_notify::DesktopPresenceSummary {
                any_focused: update.any_focused,
                active_recently: update.active_recently,
                privacy_silence: update.privacy_silence,
            };
        }
        let any_focused = self.map.windows.iter().any(|(label, win)| {
            win.focused
                && self.reported_at.get(label).is_some_and(|at| {
                    now.saturating_duration_since(*at) < crate::remote::push::DESKTOP_FOCUS_STALE
                })
        });
        ferryx_notify::DesktopPresenceSummary {
            any_focused,
            active_recently: any_focused,
            privacy_silence: self.privacy_silence,
        }
    }
}

/// The `/api/v1/sessions` visibility rule applied to pushes: a Machine-scope Control device
/// sees machine-owned sessions; a Mirror device sees mirrored (desktop) sessions only.
pub fn device_sees_session(device: &crate::remote::auth::DeviceInfo, machine_owned: bool) -> bool {
    use crate::remote::auth::{DeviceAccessScope, DevicePermission};
    match device.access_scope {
        DeviceAccessScope::Machine => {
            machine_owned && device.permission == DevicePermission::Control
        }
        DeviceAccessScope::Mirror => !machine_owned,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn persist_relay_if_off_leaves_a_corrupt_config_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-config.json");
        std::fs::write(&path, b"{not json").unwrap();

        assert!(!persist_relay_if_off(&path, "https://relay.example").unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
    }

    #[test]
    fn persist_relay_if_off_leaves_an_unknown_mode_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-config.json");
        let saved = br#"{"mode":"meshVpn","port":43821,"allowControl":true}"#;
        std::fs::write(&path, saved).unwrap();

        assert!(!persist_relay_if_off(&path, "https://relay.example").unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), saved);
    }

    /// P19 (round 2): the trusted-overlay proof must FAIL CLOSED. An interface
    /// name alone (utun/tun/tailscale) is not authoritative — without positive
    /// Tailscale CLI confirmation the CGNAT address stays gated, and a CLI that
    /// explicitly denies the address also stays gated.
    #[test]
    fn p19_overlay_proof_fails_closed_without_authoritative_cli_confirmation() {
        struct RestoreProbe(Option<Option<bool>>);
        impl Drop for RestoreProbe {
            fn drop(&mut self) {
                *TEST_CLI_PROBE_OVERRIDE.lock() = self.0;
            }
        }
        let _restore_probe = RestoreProbe(*TEST_CLI_PROBE_OVERRIDE.lock());
        let addr = std::net::Ipv4Addr::new(100, 100, 1, 1);

        // CLI unavailable (probe returns None): utun interface must NOT be exempt.
        *TEST_CLI_PROBE_OVERRIDE.lock() = Some(None);
        assert!(
            !verify_overlay_with_interface(Some("utun5"), &addr),
            "utun interface without CLI proof must fail closed"
        );
        assert!(
            !verify_overlay_with_interface(Some("tailscale0"), &addr),
            "tailscale-named interface without CLI proof must fail closed"
        );

        // CLI present but denies the address: still gated.
        *TEST_CLI_PROBE_OVERRIDE.lock() = Some(Some(false));
        assert!(!verify_overlay_with_interface(Some("utun5"), &addr));

        // Positive CLI confirmation is the only way through.
        *TEST_CLI_PROBE_OVERRIDE.lock() = Some(Some(true));
        assert!(verify_overlay_with_interface(Some("utun5"), &addr));

        // Non-tunnel interfaces are never exempt regardless of CLI.
        #[cfg(not(windows))]
        assert!(!verify_overlay_with_interface(Some("en0"), &addr));

        #[cfg(windows)]
        {
            *TEST_CLI_PROBE_OVERRIDE.lock() = Some(Some(true));
            assert!(verify_overlay_with_interface(Some("Ethernet"), &addr));

            *TEST_CLI_PROBE_OVERRIDE.lock() = Some(Some(false));
            assert!(!verify_overlay_with_interface(Some("Ethernet"), &addr));
        }

        // Missing interface with explicit CLI denial fails immediately closed.
        *TEST_CLI_PROBE_OVERRIDE.lock() = Some(Some(false));
        assert!(!verify_overlay_with_interface(None, &addr));

        // Missing interface: fail closed.
        *TEST_CLI_PROBE_OVERRIDE.lock() = Some(None);
        assert!(!verify_overlay_with_interface(None, &addr));

        *TEST_CLI_PROBE_OVERRIDE.lock() = None;
    }

    use super::*;
    use crate::remote::auth::DevicePermission;
    use crate::terminal::{PtyManager, TerminalOutputHub};

    fn test_state(
        config_path: PathBuf,
        auth_path: PathBuf,
    ) -> (RemoteGatewayState, WorkspaceRegistry, Arc<TerminalService>) {
        let pty = Arc::new(PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal = Arc::new(TerminalService::new(pty, hub));
        let registry = WorkspaceRegistry::new();
        let state = RemoteGatewayState::new_with_paths(
            Arc::clone(&terminal),
            registry.clone(),
            Some(config_path),
            Some(auth_path),
        );
        (state, registry, terminal)
    }

    /// Test-only [`InterfaceResolver`] returning fixed, injected addresses so
    /// resolution logic can be exercised without depending on the host's
    /// actual network configuration.
    struct MockInterfaceResolver {
        local_network: Result<std::net::Ipv4Addr, String>,
        tailscale: Result<std::net::Ipv4Addr, String>,
    }

    impl InterfaceResolver for MockInterfaceResolver {
        fn local_network_address(&self) -> Result<std::net::Ipv4Addr, String> {
            self.local_network.clone()
        }

        fn tailscale_address(&self) -> Result<std::net::Ipv4Addr, String> {
            self.tailscale.clone()
        }
    }

    #[test]
    fn agent_control_setting_survives_a_restart() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let config_path = dir.path().join("config.json");
        let auth_path = dir.path().join("auth.json");
        let (state, registry, terminal) = test_state(config_path.clone(), auth_path.clone());
        assert!(
            !state.agent_control_settings().enabled,
            "a fresh state starts off"
        );

        let saved = state
            .set_agent_control(true, vec!["dev-b".into(), " dev-a ".into(), "dev-b".into()])
            .expect("save the agent control setting");
        assert!(saved.enabled);
        assert_eq!(
            saved.excluded_device_ids,
            vec!["dev-a".to_string(), "dev-b".to_string()]
        );
        let file = dir
            .path()
            .join(crate::agent_control::policy::AGENT_CONTROL_FILE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file)
                .expect("setting file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        drop(state);

        let reopened = RemoteGatewayState::new_with_paths(
            terminal,
            registry,
            Some(config_path),
            Some(auth_path),
        );
        let settings = reopened.agent_control_settings();
        assert!(
            settings.enabled,
            "the switch is read back from {}",
            file.display()
        );
        assert_eq!(
            settings.excluded_device_ids,
            vec!["dev-a".to_string(), "dev-b".to_string()]
        );
        assert!(reopened.agent_control_policy.permits("dev-c"));
        assert!(!reopened.agent_control_policy.permits("dev-a"));
    }

    #[test]
    fn an_upgraded_install_with_a_control_grant_stays_enabled() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let config_path = dir.path().join("config.json");
        let auth_path = dir.path().join("auth.json");
        let file = dir
            .path()
            .join(crate::agent_control::policy::AGENT_CONTROL_FILE);
        let device_id = {
            let auth = AuthManager::with_persistence(Some(auth_path.clone()));
            let pin = auth
                .issue_test_grant(
                    DevicePermission::Control,
                    crate::remote::auth::DeviceAccessScope::Machine,
                )
                .expect("machine control pin");
            let (_token, device) = auth.exchange_pairing_code(&pin, "hub").expect("exchange");
            device.id
        };
        assert!(
            !file.exists(),
            "a build before this one never wrote the setting"
        );

        let (state, registry, terminal) = test_state(config_path.clone(), auth_path.clone());
        assert!(
            state.agent_control_policy.permits(&device_id),
            "an existing Control grant keeps working"
        );
        let written: crate::agent_control::policy::PersistedAgentControl = serde_json::from_slice(
            &std::fs::read(&file).expect("the kept setting is written once"),
        )
        .expect("parse the kept setting");
        assert!(written.enabled);

        state
            .set_agent_control(false, Vec::new())
            .expect("turn it off");
        drop(state);
        let reopened = RemoteGatewayState::new_with_paths(
            terminal,
            registry,
            Some(config_path),
            Some(auth_path),
        );
        assert!(
            !reopened.agent_control_policy.permits(&device_id),
            "the upgrade rule runs only while the file is missing"
        );

        let fresh = tempfile::TempDir::new().expect("tempdir");
        let (fresh_state, _, _) = test_state(
            fresh.path().join("config.json"),
            fresh.path().join("auth.json"),
        );
        assert!(
            !fresh_state.agent_control_settings().enabled,
            "no grant, no file: off"
        );
    }

    #[test]
    fn test_relay_mode_configuration() {
        // RemoteNetworkMode::Relay serializes to the expected camelCase wire value.
        let mode_json = serde_json::to_string(&RemoteNetworkMode::Relay).expect("serialize mode");
        assert_eq!(mode_json, "\"relay\"");
        let mode_back: RemoteNetworkMode =
            serde_json::from_str(&mode_json).expect("deserialize mode");
        assert_eq!(mode_back, RemoteNetworkMode::Relay);

        // RemoteGatewayConfig with a relay_url round-trips through JSON.
        let config = RemoteGatewayConfig {
            mode: RemoteNetworkMode::Relay,
            port: REMOTE_GATEWAY_PORT,
            allow_control: true,
            relay_url: Some("https://relay.example.com".to_string()),
        };
        let config_json = serde_json::to_string(&config).expect("serialize config");
        assert!(config_json.contains(r#""mode":"relay""#));
        assert!(config_json.contains(r#""relayUrl":"https://relay.example.com""#));
        let config_back: RemoteGatewayConfig =
            serde_json::from_str(&config_json).expect("deserialize config");
        assert_eq!(config_back.mode, RemoteNetworkMode::Relay);
        assert_eq!(
            config_back.relay_url,
            Some("https://relay.example.com".to_string())
        );

        // The relay URL persists to disk and is restored on reopen.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let config_path = dir.path().join("config.json");
        let auth_path = dir.path().join("auth.json");
        let (state, registry, terminal) = test_state(config_path.clone(), auth_path.clone());

        {
            let mut config = state.config.write();
            config.mode = RemoteNetworkMode::Relay;
            config.relay_url = Some("https://relay.example.com".to_string());
        }
        state.persist_config().expect("persist");

        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).expect("read persisted config"))
                .expect("parse persisted config");
        assert_eq!(on_disk["mode"], "relay");
        assert_eq!(on_disk["relayUrl"], "https://relay.example.com");

        let reopened = RemoteGatewayState::new_with_paths(
            terminal,
            registry,
            Some(config_path),
            Some(auth_path),
        );
        let reopened_config = reopened.config.read().clone();
        assert_eq!(reopened_config.mode, RemoteNetworkMode::Relay);
        assert_eq!(
            reopened_config.relay_url,
            Some("https://relay.example.com".to_string())
        );
    }

    #[test]
    fn test_interface_resolver_portable() {
        // This smoke test requires an active IPv4 network, but no remote server
        // or Internet response. Exercise the Windows probe path on Unix too.
        let addresses = portable_ipv4_interface_addresses().expect("active IPv4 route");
        assert!(!addresses.is_empty());
        let address = SystemInterfaceResolver
            .local_network_address()
            .expect("active local network IPv4 interface");
        assert!(!address.is_unspecified());
        assert!(!address.is_loopback());
        assert!(!is_tailscale_cgnat_address(&address));
        std::net::UdpSocket::bind((address, 0)).expect("resolved address is locally bindable");
    }

    #[test]
    fn p15_offline_lan_survives_both_route_failures() {
        use std::net::Ipv4Addr;

        // Given: only on-link LAN is usable; neither off-link route exists.
        let lan = Ipv4Addr::new(192, 168, 50, 7);
        let cgnat = Ipv4Addr::new(100, 88, 12, 4);
        let mut probes = Vec::new();
        let inventory_read = std::cell::Cell::new(false);

        // When: execute the production non-Unix fallback and LAN selector.
        let result = non_unix_ipv4_interface_addresses_with(
            |destination| {
                probes.push(destination.to_owned());
                Err("fixture: no off-link route".to_owned())
            },
            || {
                inventory_read.set(true);
                Ok(vec![cgnat, lan])
            },
        )
        .and_then(|addresses| {
            select_local_network_address(addresses, None)
                .ok_or_else(|| "fixture: no eligible LAN address".to_owned())
        });

        // Then: route failures cannot hide a usable adapter or select CGNAT.
        assert_eq!(probes, ["8.8.8.8:80", "100.100.100.100:80"]);
        assert_eq!(result, Ok(lan));
        assert!(inventory_read.get());
    }

    #[test]
    fn p15_offline_lan_rejects_cgnat_only_inventory() {
        use std::net::Ipv4Addr;

        // Given: a Tailscale-only inventory and no usable preferred route.
        let inventory = [
            Ipv4Addr::new(100, 64, 0, 0),
            Ipv4Addr::new(100, 127, 255, 255),
        ];
        // When / Then: LocalNetwork must not expose the Tailscale adapter.
        assert_eq!(select_local_network_address(inventory, None), None);
    }

    #[test]
    fn test_interface_resolver_multihoming() {
        use std::net::Ipv4Addr;

        let bridge = Ipv4Addr::new(172, 17, 0, 1);
        let lan = Ipv4Addr::new(192, 168, 1, 42);
        let public = Ipv4Addr::new(203, 0, 113, 5);
        let tailscale = Ipv4Addr::new(100, 88, 12, 4);
        assert_eq!(
            select_local_network_address([bridge, lan, public], Some(lan)),
            Some(lan)
        );
        assert_eq!(
            select_local_network_address([bridge, public], Some(public)),
            Some(public)
        );
        assert_eq!(select_local_network_address([public, lan], None), Some(lan));
        assert_eq!(
            select_local_network_address([tailscale, lan], Some(tailscale)),
            Some(lan)
        );
        assert_eq!(
            select_local_network_address(
                [Ipv4Addr::UNSPECIFIED, Ipv4Addr::LOCALHOST, tailscale],
                None
            ),
            None
        );
    }

    #[test]
    fn test_interface_resolver_address_selection() {
        use std::net::Ipv4Addr;

        let resolver = MockInterfaceResolver {
            local_network: Ok(Ipv4Addr::new(192, 168, 1, 42)),
            tailscale: Ok(Ipv4Addr::new(100, 88, 12, 4)),
        };

        // Off never needs an extra bind address.
        assert_eq!(resolver.resolve(RemoteNetworkMode::Off), Ok(None));

        // LocalNetwork resolves to the detected LAN address.
        assert_eq!(
            resolver.resolve(RemoteNetworkMode::LocalNetwork),
            Ok(Some(Ipv4Addr::new(192, 168, 1, 42)))
        );

        // Tailscale resolves to the detected CGNAT address.
        assert_eq!(
            resolver.resolve(RemoteNetworkMode::Tailscale),
            Ok(Some(Ipv4Addr::new(100, 88, 12, 4)))
        );

        // Tailscale resolution surfaces an error when no interface is found,
        // it must never silently fall back to a wildcard bind.
        let no_tailscale = MockInterfaceResolver {
            local_network: Ok(Ipv4Addr::new(10, 0, 0, 5)),
            tailscale: Err("no active Tailscale IPv4 interface found".into()),
        };
        assert!(no_tailscale.resolve(RemoteNetworkMode::Tailscale).is_err());

        // CGNAT range classification: 100.64.0.0/10 only.
        assert!(is_tailscale_cgnat_address(&Ipv4Addr::new(100, 64, 0, 0)));
        assert!(is_tailscale_cgnat_address(&Ipv4Addr::new(100, 100, 1, 1)));
        assert!(is_tailscale_cgnat_address(&Ipv4Addr::new(
            100, 127, 255, 255
        )));
        assert!(!is_tailscale_cgnat_address(&Ipv4Addr::new(100, 63, 0, 0)));
        assert!(!is_tailscale_cgnat_address(&Ipv4Addr::new(100, 128, 0, 0)));
        assert!(!is_tailscale_cgnat_address(&Ipv4Addr::new(192, 168, 1, 1)));
        assert!(!is_tailscale_cgnat_address(&Ipv4Addr::new(127, 0, 0, 1)));
    }

    #[test]
    fn enabled_gateway_persists_config_and_restores_on_reopen() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let config_path = dir.path().join("config.json");
        let auth_path = dir.path().join("auth.json");
        let (state, registry, terminal) = test_state(config_path.clone(), auth_path.clone());

        {
            let mut config = state.config.write();
            config.mode = RemoteNetworkMode::LocalNetwork;
            config.port = 45678;
            config.allow_control = false;
        }
        *state.is_running.write() = true;
        *state.bound_address.write() = Some("0.0.0.0:45678".into());
        let code = state
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::Control);
        let (token, device) = state
            .auth_manager
            .exchange_pairing_code(&code, "Phone")
            .expect("pair");
        state.persist_config().expect("persist");

        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).expect("read persisted config"))
                .expect("parse persisted config");
        assert_eq!(on_disk["mode"], "localNetwork");
        assert_eq!(on_disk["port"], 45678);
        assert_eq!(on_disk["allowControl"], false);
        assert_eq!(on_disk["restartPolicy"], "restoreListener");

        let reopened = RemoteGatewayState::new_with_paths(
            terminal,
            registry,
            Some(config_path),
            Some(auth_path),
        );
        let config = reopened.config.read().clone();
        assert_eq!(config.mode, RemoteNetworkMode::LocalNetwork);
        assert_eq!(config.port, REMOTE_GATEWAY_PORT);
        assert!(!config.allow_control);
        assert_eq!(
            config.restart_policy(),
            RemoteRestartPolicy::RestoreListener
        );
        assert!(!*reopened.is_running.read());
        assert!(reopened.bound_address.read().is_none());

        let devices = reopened.auth_manager.list_devices();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, device.id);
        assert!(reopened.auth_manager.validate_token(&token).is_ok());
    }

    #[test]
    fn daemon_default_state_is_off_and_uses_supplied_terminal_service() {
        let pty = Arc::new(PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal = Arc::new(TerminalService::new(pty, hub));
        let state = RemoteGatewayState::new_with_backend(
            Arc::clone(&terminal) as Arc<dyn RemoteSessionBackend>,
            WorkspaceRegistry::new(),
        );

        assert_eq!(state.config.read().mode, RemoteNetworkMode::Off);
        assert!(!*state.is_running.read());
    }

    #[test]
    fn set_device_selection_never_moves_desktop_focus() {
        // Desktop-focus invariant (todo 11, IS-4): a remote device's selection must not
        // touch the desktop's own `active_selection` / `active_session` channels. Set a
        // device selection, then publish a desktop selection, and assert the device's
        // focus is still its own and the desktop's is unchanged by the device.
        let pty = Arc::new(PtyManager::new());
        let hub = Arc::new(TerminalOutputHub::default());
        let terminal = Arc::new(TerminalService::new(pty, hub));
        let state = RemoteGatewayState::new_with_backend(
            Arc::clone(&terminal) as Arc<dyn RemoteSessionBackend>,
            WorkspaceRegistry::new(),
        );

        let device_sel = RemoteActiveDesktopSelection {
            workspace_id: Some("device-ws".to_string()),
            session_id: Some("device-session".to_string()),
            ..RemoteActiveDesktopSelection::default()
        };
        state.set_device_selection("phone", &device_sel);
        // The remote selection left desktop focus untouched.
        assert!(state.active_selection().is_none());
        assert_eq!(state.active_session_watch_rx().borrow().as_deref(), None);

        // The desktop publishes its own focus; the device's focus is independent of it.
        let desktop_sel = RemoteActiveDesktopSelection {
            workspace_id: Some("desktop-ws".to_string()),
            session_id: Some("desktop-session".to_string()),
            ..RemoteActiveDesktopSelection::default()
        };
        state.set_active_selection(desktop_sel);
        assert_eq!(
            state.device_focused_session("phone").as_deref(),
            Some("device-session"),
            "desktop focus change must not move the device's own selection"
        );
        assert_eq!(
            state.active_session_watch_rx().borrow().as_deref(),
            Some("desktop-session")
        );
    }

    #[test]
    fn persisted_enabled_config_file_loads_enabled_mode_with_unbound_initial_state() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let config_path = dir.path().join("config.json");
        let auth_path = dir.path().join("auth.json");
        std::fs::write(
            &config_path,
            r#"{"mode":"localNetwork","port":41234,"allowControl":true}"#,
        )
        .expect("write enabled config");

        let (state, _, _) = test_state(config_path, auth_path);
        let config = state.config.read().clone();
        assert_eq!(config.mode, RemoteNetworkMode::LocalNetwork);
        assert_eq!(config.port, REMOTE_GATEWAY_PORT);
        assert!(config.allow_control);
        assert_eq!(
            config.restart_policy(),
            RemoteRestartPolicy::RestoreListener
        );
        assert!(!*state.is_running.read());
        assert!(state.bound_address.read().is_none());
    }

    /// Builds a lookup over an explicit variable set so the platform-specific resolution order
    /// can be exercised on any host without mutating process environment.
    fn lookup_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        |variable: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == variable)
                .map(|(_, value)| OsString::from(*value))
        }
    }

    #[test]
    fn explicit_data_dir_override_wins_over_platform_home() {
        let resolved = resolve_remote_data_dir(lookup_from(&[
            ("FERRYX_DATA_DIR", "/explicit/base"),
            ("HOME", "/home/user"),
            ("LOCALAPPDATA", r"C:\Users\user\AppData\Local"),
        ]))
        .expect("override must resolve");

        assert_eq!(resolved, PathBuf::from("/explicit/base").join("remote"));
    }

    #[test]
    fn credentials_are_never_placed_in_a_shared_scratch_directory() {
        // Windows leaves HOME unset, which previously fell through to `std::env::temp_dir()` and
        // wrote plaintext device tokens into the shared TEMP directory.
        assert!(
            resolve_remote_data_dir(lookup_from(&[("TMP", r"C:\Windows\Temp")])).is_none(),
            "with no per-user variable set, persistence must be declined rather than redirected"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_prefers_localappdata_and_accepts_userprofile() {
        let localappdata = resolve_remote_data_dir(lookup_from(&[
            ("LOCALAPPDATA", r"C:\Users\user\AppData\Local"),
            ("USERPROFILE", r"C:\Users\user"),
        ]))
        .expect("LOCALAPPDATA must resolve");
        assert_eq!(
            localappdata,
            PathBuf::from(r"C:\Users\user\AppData\Local")
                .join("Ferryx")
                .join("remote")
        );

        let userprofile =
            resolve_remote_data_dir(lookup_from(&[("USERPROFILE", r"C:\Users\user")]))
                .expect("USERPROFILE must resolve when LOCALAPPDATA is absent");
        assert_eq!(
            userprofile,
            PathBuf::from(r"C:\Users\user")
                .join(".ferryx")
                .join("remote")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_resolves_under_home_and_ignores_windows_variables() {
        let resolved = resolve_remote_data_dir(lookup_from(&[("HOME", "/home/user")]))
            .expect("HOME must resolve");
        assert_eq!(
            resolved,
            PathBuf::from("/home/user").join(".ferryx").join("remote")
        );

        assert!(
            resolve_remote_data_dir(lookup_from(&[(
                "LOCALAPPDATA",
                r"C:\Users\user\AppData\Local"
            )]))
            .is_none(),
            "Windows-only variables must not be honored on Unix"
        );
    }

    #[tokio::test]
    async fn test_workspace_snapshot_expired_cache_awaits_rebuild_and_reflects_external_changes() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(&repo_root).expect("create repo");
        crate::worktree::run_git(&repo_root, &["init"]).expect("git init");
        crate::worktree::run_git(
            &repo_root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )
        .expect("git commit");

        let registry = crate::worktree::WorkspaceRegistry::new();
        let workspace_id = "ws-external-refresh-p16";
        registry
            .register(workspace_id, &repo_root)
            .expect("register");
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            registry.clone(),
        ));
        let initial_time = std::time::Instant::now();

        // 1. Initial snapshot: cache populated, no external worktree
        let initial = state
            .workspace_snapshot_at(initial_time)
            .await
            .expect("initial snapshot");
        assert!(!initial
            .worktrees_for(workspace_id, None)
            .iter()
            .any(|worktree| worktree.worktree_label.as_deref() == Some("external-change")));
        assert_eq!(state.snapshot_build_count(), 1);

        // 2. External git worktree created via CLI (does not bump registry revision)
        let manager = registry.manager(workspace_id).expect("manager");
        let identity = crate::worktree::WorktreeIdentity {
            ws_id: workspace_id.to_string(),
            slug: "external-change".to_string(),
        };
        let external_path = manager
            .worktree_path_for(&identity.ws_id, &identity.slug)
            .expect("external path");
        let external_path_normalized = crate::worktree::normalize_path_for_git(&external_path);
        let external_path_text = external_path_normalized.to_string_lossy().into_owned();
        crate::worktree::run_git(
            &repo_root,
            &[
                "worktree",
                "add",
                "-b",
                "external-change",
                &external_path_text,
            ],
        )
        .expect("external git worktree add");

        // Within refresh interval: served from cache (still without external-change)
        let before_interval = state
            .workspace_snapshot_at(initial_time + WORKSPACE_SNAPSHOT_REFRESH_INTERVAL / 2)
            .await
            .expect("cached snapshot before expiry");
        assert!(!before_interval
            .worktrees_for(workspace_id, None)
            .iter()
            .any(|worktree| worktree.worktree_label.as_deref() == Some("external-change")));
        assert_eq!(state.snapshot_build_count(), 1);

        // 3. After refresh interval has expired:
        // P16 remediation: an explicit list request must immediately reflect the external change
        // rather than returning an intentionally stale snapshot and postponing freshness to the next request.
        let after_interval = state
            .workspace_snapshot_at(initial_time + WORKSPACE_SNAPSHOT_REFRESH_INTERVAL)
            .await
            .expect("snapshot after refresh interval");
        assert!(
            after_interval
                .worktrees_for(workspace_id, None)
                .iter()
                .any(|worktree| worktree.worktree_label.as_deref() == Some("external-change")),
            "P16: snapshot request after refresh interval expired must reflect external worktree changes immediately"
        );
        assert_eq!(state.snapshot_build_count(), 2);

        // 4. Now simulate external removal via CLI (again does not bump registry revision)
        crate::worktree::run_git(
            &repo_root,
            &["worktree", "remove", "--force", &external_path_text],
        )
        .expect("external git worktree remove");

        // After another refresh interval, removal must be immediately reflected
        let after_removal = state
            .workspace_snapshot_at(initial_time + WORKSPACE_SNAPSHOT_REFRESH_INTERVAL * 2)
            .await
            .expect("snapshot after removal interval");
        assert!(
            !after_removal
                .worktrees_for(workspace_id, None)
                .iter()
                .any(|worktree| worktree.worktree_label.as_deref() == Some("external-change")),
            "P16: snapshot request after removal and refresh interval expired must reflect removal immediately"
        );
        assert_eq!(state.snapshot_build_count(), 3);
    }

    #[tokio::test]
    async fn test_phase4_gateway_state_browser_backend_and_epoch_bump() {
        let terminal = Arc::new(TerminalService::default());
        let registry = WorkspaceRegistry::new();
        let state = RemoteGatewayState::new(terminal, registry);

        // Service epoch defaults to 1
        assert_eq!(state.browser_service_epoch(), 1);
        let bumped = state.bump_browser_service_epoch();
        assert_eq!(bumped, 2);
        assert_eq!(state.browser_service_epoch(), 2);

        // Browser backend defaults to unavailable; inject absent private temp socket to test deterministically
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let absent_socket = temp_dir.path().join("absent-browser.sock");
        let local_backend = Arc::new(crate::remote::browser_backend::LocalIpcBrowserBackend::new(
            absent_socket.to_string_lossy().to_string(),
            None,
        ));
        state.set_browser_backend(local_backend);
        let caps = state.browser_backend().capabilities().await;
        assert!(!caps.browser_available);

        // Inject in-process backend
        let test_backend = Arc::new(crate::remote::browser_backend::InProcessTestBackend::new());
        state.set_browser_backend(test_backend);
        let scope = crate::remote::browser_backend::DesktopScope {
            workspace_id: "ws1".into(),
            worktree_slug: "main".into(),
        };
        let sessions = state
            .browser_backend()
            .list_sessions(&scope)
            .await
            .expect("list sessions");
        assert!(sessions.is_empty());
    }
}
