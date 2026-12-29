use super::*;
use std::collections::HashMap;

/// A fake process table: pid -> (ppid, session, tty); missing pids are `Vanished`, pids in
/// `unreadable` exist but cannot be read.
struct Table {
    procs: HashMap<u32, ProcInfo>,
    unreadable: HashSet<u32>,
}

impl ProcTable for Table {
    fn info(&self, pid: u32) -> Result<ProcInfo, ProcError> {
        if self.unreadable.contains(&pid) {
            return Err(ProcError::Unreadable);
        }
        self.procs.get(&pid).copied().ok_or(ProcError::Vanished)
    }
}

fn table(rows: &[(u32, u32, u32, Option<u64>)]) -> Table {
    Table {
        procs: rows
            .iter()
            .map(|&(pid, ppid, session, tty)| {
                (
                    pid,
                    ProcInfo {
                        ppid,
                        session: Some(session),
                        tty,
                        start: u64::from(pid) * 10,
                    },
                )
            })
            .collect(),
        unreadable: HashSet::new(),
    }
}

fn peer(pid: u32) -> PeerOrigin {
    PeerOrigin::Process(PeerProcess {
        pid,
        start: u64::from(pid) * 10,
    })
}

/// launchd(1) -> terminal(50, session 50, tty 7) -> shell(60) -> cli(70);
/// daemon(100) -> pane child 200 (session 200, tty 9) -> agent 210 -> cli 220.
fn world() -> Table {
    table(&[
        (50, 1, 50, Some(7)),
        (60, 50, 50, Some(7)),
        (70, 60, 50, Some(7)),
        (100, 1, 100, None),
        (200, 100, 200, Some(9)),
        (210, 200, 200, Some(9)),
        (220, 210, 200, Some(9)),
    ])
}

#[test]
fn a_pane_descendant_is_refused_and_an_outside_process_is_not() {
    let procs = world();
    let panes = PaneSet::of([200], &procs);
    assert!(refusal(peer(220), &panes, &procs).is_some_and(|why| why.contains("pane")));
    assert!(refusal(peer(200), &panes, &procs).is_some());
    assert_eq!(refusal(peer(70), &panes, &procs), None);
}

#[test]
fn a_reparented_pane_process_is_still_refused_by_session_or_terminal() {
    let mut procs = world();
    // `(cli &)`: the cli's parent exited and it was reparented to pid 1.
    procs.procs.insert(
        230,
        ProcInfo {
            ppid: 1,
            session: Some(200),
            tty: Some(9),
            start: 2300,
        },
    );
    let panes = PaneSet::of([200], &procs);
    assert!(refusal(peer(230), &panes, &procs).is_some_and(|why| why.contains("session 200")));
    // `setsid` kept the pane terminal: refused by terminal.
    procs.procs.insert(
        240,
        ProcInfo {
            ppid: 1,
            session: Some(240),
            tty: Some(9),
            start: 2400,
        },
    );
    assert!(refusal(peer(240), &panes, &procs).is_some_and(|why| why.contains("terminal 9")));
}

#[test]
fn a_reused_pid_and_an_ancestor_that_vanishes_mid_walk_are_refused() {
    let mut procs = world();
    let panes = PaneSet::of([200], &procs);
    // The pid that connected was 70 started at 700; now 70 is another process.
    let stale = PeerOrigin::Process(PeerProcess { pid: 70, start: 1 });
    assert!(refusal(stale, &panes, &procs).is_some_and(|why| why.contains("reused")));
    // The shell (60) exits between reading the cli and walking up: fail closed.
    procs.procs.remove(&60);
    assert!(refusal(peer(70), &panes, &procs).is_some_and(|why| why.contains("changed")));
}

#[test]
fn unknown_or_unreadable_peers_are_refused() {
    let mut procs = world();
    let panes = PaneSet::of([200], &procs);
    assert!(refusal(PeerOrigin::Unknown, &panes, &procs).is_some());
    assert!(
        refusal(peer(999), &panes, &procs).is_some(),
        "a peer that is gone is refused"
    );
    procs.unreadable.insert(70);
    assert!(
        refusal(peer(70), &panes, &procs).is_some(),
        "an unreadable peer is refused"
    );
    procs.unreadable.clear();
    // An unreadable ancestor (a root sshd) ends the walk outside the panes...
    procs.unreadable.insert(50);
    assert_eq!(refusal(peer(70), &panes, &procs), None);
    // ...and a pane process under a root `sudo` is still caught by its session.
    procs.procs.insert(
        250,
        ProcInfo {
            ppid: 245,
            session: Some(200),
            tty: Some(9),
            start: 2500,
        },
    );
    procs.unreadable.insert(245);
    assert!(refusal(peer(250), &panes, &procs).is_some());
}

/// A token alone (Windows loopback TCP) does not tell the owner from a pane process that
/// read the token file: refused whatever the pane set, even with no panes at all.
#[test]
fn a_token_authenticated_peer_is_refused() {
    let procs = world();
    for panes in [PaneSet::default(), PaneSet::of([200], &procs)] {
        assert!(refusal(PeerOrigin::TokenAuthenticated, &panes, &procs)
            .is_some_and(|why| why.contains("transport token")));
    }
}

/// hidepid: a live process without a /proc entry for us is unreadable (the walk ends
/// outside), and only a reaped one is vanished (the walk fails closed).
#[cfg(target_os = "linux")]
#[test]
fn a_hidden_live_process_is_unreadable_and_a_reaped_one_vanished() {
    assert_eq!(
        absent_or_hidden(1),
        ProcError::Unreadable,
        "pid 1 always exists"
    );
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn true");
    let pid = child.id();
    child.wait().expect("reap");
    assert_eq!(absent_or_hidden(pid), ProcError::Vanished);
}

#[cfg(unix)]
#[test]
fn the_real_process_table_is_read() {
    let me = std::process::id();
    let origin = identify(Some(me));
    assert!(matches!(origin, PeerOrigin::Process(PeerProcess { pid, .. }) if pid == me));
    let parent = proc_info(me).expect("own process").ppid;
    // This test process is not under a pane...
    assert_eq!(refusal(origin, &PaneSet::default(), &SystemProcs), None);
    // ...but it is when its parent is a pane child.
    let panes = PaneSet::of([parent], &SystemProcs);
    assert!(refusal(origin, &panes, &SystemProcs).is_some());
}

#[cfg(unix)]
#[test]
fn the_peer_pid_of_a_socketpair_is_this_process() {
    use std::os::unix::io::AsRawFd;
    let (left, _right) = std::os::unix::net::UnixStream::pair().expect("pair");
    assert_eq!(peer_pid(left.as_raw_fd()), Some(std::process::id()));
}

