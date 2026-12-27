use super::*;
use crate::daemon::supervisor_peer::{ProcError, ProcInfo};
use std::collections::{HashMap, HashSet};

/// A raw row DWORD the way the kernel lays out network-order bytes in memory.
fn raw(bytes: [u8; 4]) -> u32 {
    u32::from_ne_bytes(bytes)
}
fn raw_port(port: u16) -> u32 {
    let [hi, lo] = port.to_be_bytes();
    raw([hi, lo, 0, 0])
}
fn addr(text: &str) -> SocketAddr {
    text.parse().unwrap()
}
fn v4(state: u32, local: &str, remote: &str, pid: u32) -> TcpRow {
    let (l, r) = (addr(local), addr(remote));
    let ip = |a: SocketAddr| match a.ip() {
        IpAddr::V4(ip) => raw(ip.octets()),
        IpAddr::V6(_) => unreachable!(),
    };
    v4_row(
        state,
        (ip(l), raw_port(l.port())),
        (ip(r), raw_port(r.port())),
        pid,
    )
}

#[test]
fn a_kernel_row_decodes_to_the_endpoints_it_names() {
    let row = v4(
        TCP_STATE_ESTABLISHED,
        "127.0.0.1:50123",
        "127.0.0.1:4100",
        77,
    );
    assert_eq!(row.local, addr("127.0.0.1:50123"));
    assert_eq!(row.remote, addr("127.0.0.1:4100"));
    let ip6 = "::1".parse::<Ipv6Addr>().unwrap().octets();
    let row = v6_row(
        TCP_STATE_ESTABLISHED,
        (ip6, 0, raw_port(50124)),
        (ip6, 0, raw_port(4100)),
        78,
    );
    assert_eq!(row.local, addr("[::1]:50124"));
    assert_eq!(row.remote, addr("[::1]:4100"));
    let scoped = v6_row(
        5,
        (ip6, 3u32.to_be(), raw_port(1)),
        (ip6, 0, raw_port(2)),
        1,
    );
    let SocketAddr::V6(local) = scoped.local else {
        unreachable!()
    };
    assert_eq!(
        local.scope_id(),
        3,
        "scope ids are network order in the row"
    );
}

/// The client row is the one whose local end is the accepted peer and whose remote end is
/// the listener; the daemon's own (reversed) row, other connections, non-established rows
/// and ambiguous or kernel-owned rows never name the owner.
#[test]
fn only_the_exact_client_row_names_the_owner() {
    let peer = addr("127.0.0.1:50123");
    let listening = addr("127.0.0.1:4100");
    let daemon_side = v4(
        TCP_STATE_ESTABLISHED,
        "127.0.0.1:4100",
        "127.0.0.1:50123",
        10,
    );
    let client = v4(
        TCP_STATE_ESTABLISHED,
        "127.0.0.1:50123",
        "127.0.0.1:4100",
        77,
    );
    let other = v4(
        TCP_STATE_ESTABLISHED,
        "127.0.0.1:50124",
        "127.0.0.1:4100",
        88,
    );
    let other_listener = v4(
        TCP_STATE_ESTABLISHED,
        "127.0.0.1:50123",
        "127.0.0.1:4101",
        99,
    );
    let other_ip = v4(
        TCP_STATE_ESTABLISHED,
        "127.0.0.2:50123",
        "127.0.0.1:4100",
        99,
    );
    assert_eq!(
        owning_pid(
            &[daemon_side, other, other_listener, other_ip, client],
            peer,
            listening
        ),
        Some(77)
    );
    assert_eq!(
        owning_pid(
            &[daemon_side, other, other_listener, other_ip],
            peer,
            listening
        ),
        None
    );
    let closing = TcpRow { state: 8, ..client };
    assert_eq!(owning_pid(&[closing], peer, listening), None);
    let twin = TcpRow { pid: 78, ..client };
    assert_eq!(
        owning_pid(&[client, twin], peer, listening),
        None,
        "ambiguous"
    );
    for pid in [0, 4] {
        assert_eq!(
            owning_pid(&[TcpRow { pid, ..client }], peer, listening),
            None
        );
    }
    let ip6 = "::1".parse::<Ipv6Addr>().unwrap().octets();
    let client6 = v6_row(
        TCP_STATE_ESTABLISHED,
        (ip6, 0, raw_port(50123)),
        (ip6, 0, raw_port(4100)),
        66,
    );
    assert_eq!(
        owning_pid(&[client, client6], addr("[::1]:50123"), addr("[::1]:4100")),
        Some(66)
    );
    assert_eq!(
        owning_pid(&[client6], peer, listening),
        None,
        "families never mix"
    );
    let scoped6 = v6_row(
        TCP_STATE_ESTABLISHED,
        (ip6, 2u32.to_be(), raw_port(50123)),
        (ip6, 0, raw_port(4100)),
        65,
    );
    assert_eq!(
        owning_pid(&[scoped6], addr("[::1]:50123"), addr("[::1]:4100")),
        None,
        "scope differs"
    );
}

#[test]
fn a_parent_created_after_its_child_is_a_reused_pid_and_ends_the_chain() {
    assert_eq!(chain_parent(40, 1000, Some(900)), 40);
    assert_eq!(chain_parent(40, 1000, Some(1000)), 40);
    assert_eq!(
        chain_parent(40, 1000, Some(1001)),
        0,
        "pid reused after the parent exited"
    );
    assert_eq!(chain_parent(40, 1000, None), 0, "parent gone or unreadable");
    assert_eq!(chain_parent(0, 1000, Some(1)), 0);
}

struct Table {
    procs: HashMap<u32, ProcInfo>,
    job: HashSet<u32>,
    job_unreadable: bool,
}
impl ProcTable for Table {
    fn info(&self, pid: u32) -> Result<ProcInfo, ProcError> {
        self.procs.get(&pid).copied().ok_or(ProcError::Vanished)
    }
}
impl WinProcTable for Table {
    fn in_pane_job(&self, peer: PeerProcess) -> Result<bool, String> {
        if self.job_unreadable {
            return Err("unreadable".into());
        }
        Ok(self.job.contains(&peer.pid))
    }
}
fn proc(ppid: u32, start: u64) -> ProcInfo {
    ProcInfo {
        ppid,
        session: None,
        tty: None,
        start,
    }
}
fn peer(pid: u32, table: &Table) -> PeerOrigin {
    PeerOrigin::Process(PeerProcess {
        pid,
        start: table.procs[&pid].start,
    })
}
/// explorer(50) -> desktop app(60); daemon(100) -> pane child(200) -> agent(210) -> cli(220);
/// orphan(230): its pane parent exited, so its chain ends at 0 but it is still in the job.
fn world() -> Table {
    let procs = [
        (50, proc(0, 1)),
        (60, proc(50, 2)),
        (100, proc(0, 3)),
        (200, proc(100, 4)),
        (210, proc(200, 5)),
        (220, proc(210, 6)),
        (230, proc(0, 7)),
    ];
    Table {
        procs: procs.into_iter().collect(),
        job: [200, 210, 220, 230].into(),
        job_unreadable: false,
    }
}

#[test]
fn the_desktop_app_may_change_the_supervisor_and_pane_processes_may_not() {
    let table = world();
    let panes = PaneSet::of([200], &table);
    assert_eq!(classify(peer(60, &table), &panes, &table), None);
    for pid in [200, 220, 230] {
        assert!(
            classify(peer(pid, &table), &panes, &table)
                .is_some_and(|why| why.contains("Ferryx pane")),
            "{pid}"
        );
    }
    // The orphan is caught by the job alone; the descendant by the parent chain alone.
    let mut no_job = world();
    no_job.job.clear();
    assert!(classify(peer(220, &no_job), &panes, &no_job).is_some());
    assert_eq!(classify(peer(230, &no_job), &panes, &no_job), None);
}

#[test]
fn an_unresolved_or_unreadable_peer_is_refused() {
    let mut table = world();
    let panes = PaneSet::of([200], &table);
    assert!(classify(PeerOrigin::TokenAuthenticated, &panes, &table).is_some());
    assert!(classify(PeerOrigin::Unknown, &panes, &table).is_some());
    let reused = PeerOrigin::Process(PeerProcess { pid: 60, start: 99 });
    assert!(classify(reused, &panes, &table).is_some_and(|why| why.contains("reused")));
    table.job_unreadable = true;
    assert!(classify(peer(60, &table), &panes, &table).is_some());
}
