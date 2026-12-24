//! Notices a local network change (a Wi-Fi switch, a new lease, a VPN) within seconds, without
//! waiting for a link that was dialed from the old address to die.
//!
//! Every [`LOCAL_ROUTE_INTERVAL`] the OS is asked which source address it would use toward a
//! public IPv4 and a public IPv6 destination, by connecting a UDP socket, which sends no packet.
//! The watcher runs only while someone holds a [`subscribe`] receiver: a paired host's mux or
//! direct worker, or the relay control link. It publishes on its own channel, never on
//! `NETWORK_CHANGED`: a control reconnect fires that one, so redialing on it would loop.

use super::direct_route::GLOBAL_DIRECT_ROUTES;
use parking_lot::Mutex;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub const LOCAL_ROUTE_INTERVAL: Duration = Duration::from_secs(2);
/// Only the routing table is consulted for these two, so any public address would do.
const PUBLIC_V4: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443);
const PUBLIC_V6: SocketAddr = SocketAddr::new(
    IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
    443,
);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SourceAddresses {
    v4: Option<Ipv4Addr>,
    v6: Option<Ipv6Addr>,
}

/// `None` means the OS has no route there, which is an ordinary state of a machine.
fn source_toward(any: IpAddr, destination: SocketAddr) -> Option<IpAddr> {
    let socket = UdpSocket::bind((any, 0)).ok()?;
    socket.connect(destination).ok()?;
    let source = socket.local_addr().ok()?.ip();
    (!source.is_unspecified()).then_some(source)
}

fn os_source_addresses() -> SourceAddresses {
    SourceAddresses {
        v4: match source_toward(Ipv4Addr::UNSPECIFIED.into(), PUBLIC_V4) {
            Some(IpAddr::V4(address)) => Some(address),
            _ => None,
        },
        v6: match source_toward(Ipv6Addr::UNSPECIFIED.into(), PUBLIC_V6) {
            Some(IpAddr::V6(address)) => Some(address),
            _ => None,
        },
    }
}

/// The last known source addresses. An IPv6 one is reduced to its /64, so that privacy address
/// rotation inside one network is not a change.
#[derive(Default)]
struct LastKnown {
    v4: Option<Ipv4Addr>,
    v6_prefix: Option<u64>,
}

impl LastKnown {
    /// Whether `now` shows a different network: a different IPv4, or a different IPv6 /64 while
    /// no IPv4 exists. Losing addresses changes nothing; what comes back is compared with what was
    /// known before.
    fn observe(&mut self, now: SourceAddresses) -> bool {
        let v6_prefix = now.v6.map(|address| (u128::from(address) >> 64) as u64);
        let changed = match (now.v4, v6_prefix) {
            (Some(v4), _) => match self.v4 {
                Some(known) => known != v4,
                None => self.v6_prefix.is_some(),
            },
            (None, Some(prefix)) => match self.v6_prefix {
                Some(known) => known != prefix,
                None => self.v4.is_some(),
            },
            (None, None) => false,
        };
        if changed {
            self.v4 = now.v4;
            self.v6_prefix = v6_prefix;
        } else {
            self.v4 = now.v4.or(self.v4);
            self.v6_prefix = v6_prefix.or(self.v6_prefix);
        }
        changed
    }
}

/// Publishes a new generation on `changes` for every network change `lookup` reveals, until
/// `retire` confirms that nobody is subscribed any more.
async fn watch_addresses(
    changes: &watch::Sender<u64>,
    mut lookup: impl FnMut() -> SourceAddresses,
    mut on_change: impl FnMut(),
    mut retire: impl FnMut() -> bool,
) {
    let mut known = LastKnown::default();
    let mut ticker = tokio::time::interval(LOCAL_ROUTE_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if known.observe(lookup()) {
                    // Backoffs are cleared before subscribers hear of the change and redial.
                    on_change();
                    changes.send_modify(|generation| *generation += 1);
                }
            }
            () = changes.closed() => {
                if retire() {
                    return;
                }
            }
        }
    }
}

struct Watcher {
    changes: Arc<watch::Sender<u64>>,
    task: tokio::task::AbortHandle,
}

static WATCHER: Mutex<Option<Watcher>> = Mutex::new(None);

/// Subscribes to local network changes, starting the watcher if it is not running. The value
/// counts the changes seen. Dropping the last receiver stops the watcher.
pub fn subscribe() -> watch::Receiver<u64> {
    let mut slot = WATCHER.lock();
    if let Some(watcher) = slot.as_ref().filter(|watcher| !watcher.task.is_finished()) {
        return watcher.changes.subscribe();
    }
    let (changes, receiver) = watch::channel(0);
    let changes = Arc::new(changes);
    let task = tokio::spawn(run(Arc::clone(&changes))).abort_handle();
    *slot = Some(Watcher { changes, task });
    receiver
}

async fn run(changes: Arc<watch::Sender<u64>>) {
    let on_change = || {
        tracing::info!("local network address changed");
        GLOBAL_DIRECT_ROUTES.clear_backoff_all();
    };
    watch_addresses(&changes, os_source_addresses, on_change, || {
        // Under the lock, so a subscriber cannot join a watcher that is about to end.
        let mut slot = WATCHER.lock();
        let unused = changes.receiver_count() == 0;
        if unused {
            *slot = None;
        }
        unused
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paired_host::direct_route::DirectRoutes;
    use tokio::sync::mpsc;

    fn v4(host: u8) -> SourceAddresses {
        SourceAddresses {
            v4: Some(Ipv4Addr::new(192, 168, 1, host)),
            v6: None,
        }
    }

    fn v6(network: u16, host: u16) -> SourceAddresses {
        SourceAddresses {
            v4: None,
            v6: Some(Ipv6Addr::new(0x2001, 0xdb8, 0, network, 0, 0, 0, host)),
        }
    }

    #[test]
    fn an_ipv4_change_fires_once() {
        let mut known = LastKnown::default();
        assert!(
            !known.observe(v4(10)),
            "the first address is the starting point"
        );
        assert!(!known.observe(v4(10)));
        assert!(known.observe(v4(11)));
        assert!(!known.observe(v4(11)));
    }

    #[test]
    fn a_rotated_ipv6_address_in_the_same_prefix_does_not_fire() {
        let mut known = LastKnown::default();
        assert!(!known.observe(v6(1, 1)));
        assert!(!known.observe(v6(1, 2)));
        assert!(
            known.observe(v6(2, 2)),
            "another /64 without IPv4 is a change"
        );

        // With IPv4 present, the IPv6 prefix does not decide.
        let dual = |network| SourceAddresses {
            v4: v4(10).v4,
            v6: v6(network, 1).v6,
        };
        let mut known = LastKnown::default();
        assert!(!known.observe(dual(1)));
        assert!(!known.observe(dual(2)));
    }

    #[test]
    fn losing_and_regaining_the_same_address_does_not_fire() {
        let mut known = LastKnown::default();
        assert!(!known.observe(v4(10)));
        assert!(!known.observe(SourceAddresses::default()));
        assert!(!known.observe(v4(10)));
        assert!(!known.observe(SourceAddresses::default()));
        assert!(
            known.observe(v4(11)),
            "what comes back is compared with the last known one"
        );
    }

    /// A watcher over a settable address, which reports each lookup it makes.
    fn watched(
        current: Arc<Mutex<SourceAddresses>>,
    ) -> (
        watch::Receiver<u64>,
        mpsc::UnboundedReceiver<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let (looked_tx, looked) = mpsc::unbounded_channel();
        let (changes, receiver) = watch::channel(0);
        let task = tokio::spawn(async move {
            let lookup = move || {
                looked_tx.send(()).expect("the test is listening");
                *current.lock()
            };
            watch_addresses(&changes, lookup, || {}, || true).await;
        });
        (receiver, looked, task)
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_reconnect_does_not_fire_the_watcher() {
        let current = Arc::new(Mutex::new(v4(10)));
        let (changes, mut looked, task) = watched(Arc::clone(&current));
        looked.recv().await.expect("starting point");

        // What a relay control reconnect does.
        DirectRoutes::new().clear_backoff_all();
        for _ in 0..3 {
            looked.recv().await.expect("lookup");
        }
        assert!(!changes.has_changed().expect("watcher running"));

        // On the current-thread runtime the lookup's result is handled before this task resumes.
        *current.lock() = v4(11);
        looked.recv().await.expect("lookup");
        looked.recv().await.expect("lookup");
        assert_eq!(*changes.borrow(), 1);
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_watcher_ends_with_its_last_subscriber() {
        let (changes, mut looked, task) = watched(Arc::new(Mutex::new(v4(10))));
        looked.recv().await.expect("starting point");
        drop(changes);
        tokio::time::timeout(LOCAL_ROUTE_INTERVAL * 3, task)
            .await
            .expect("nobody is left to watch for")
            .expect("watcher task");
    }
}
