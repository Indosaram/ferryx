//! A pane's process tree. Closing a pane ends the processes its program started, also those
//! that left the program's process group or terminal session (a command an agent moved to the
//! background, a helper that called `setsid`), and never a process outside that tree.
//!
//! Members are named by pid and start time and read from one in-process listing taken while the
//! pane's program still runs: once it exits its children are re-parented and the parent links
//! that make them the pane's are gone, and a pid that came back as another program is never
//! signalled.

#[cfg(unix)]
type Stamp = u64;
#[cfg(windows)]
type Stamp = i64;

/// One process of a pane's tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    pub pid: u32,
    started: Option<Stamp>,
}

/// `(pid, parent, started)` of every process the listing shows; empty when there is no listing.
/// A zombie has ended: it only waits for its parent to reap it. Inside a container whose PID 1
/// reaps nothing, a killed member stays a zombie for good; it is neither signalled nor waited for.
#[cfg(unix)]
fn rows() -> Vec<(u32, u32, Option<Stamp>)> {
    super::listing::sample()
        .unwrap_or_default()
        .iter()
        .filter_map(|row| Some((row.pid?, row.parent?, row.started)))
        .filter(|row| !zombie(row.0))
        .collect()
}

/// Whether `pid` is a zombie. Linux reads it from `/proc/<pid>/stat`; elsewhere launchd and
/// init reap at once, so a process that is listed runs.
#[cfg(target_os = "linux")]
pub(crate) fn zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rfind(')')
            .and_then(|close| stat[close + 1..].split_ascii_whitespace().next())
            .is_some_and(|state| state == "Z" || state == "X")
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn zombie(_pid: u32) -> bool {
    false
}

#[cfg(windows)]
fn rows() -> Vec<(u32, u32, Option<Stamp>)> {
    super::listing::sample()
        .unwrap_or_default()
        .iter()
        .map(|row| (row.pid, row.parent, row.created))
        .collect()
}

/// Every descendant of `root`, not `root` itself.
pub fn descendants(root: u32) -> Vec<Member> {
    descendants_in(root, &rows())
}

fn descendants_in(root: u32, rows: &[(u32, u32, Option<Stamp>)]) -> Vec<Member> {
    let started = |pid: u32| rows.iter().find(|row| row.0 == pid).and_then(|row| row.2);
    let mut found: Vec<Member> = Vec::new();
    let mut frontier = vec![(root, started(root))];
    while let Some((parent, parent_started)) = frontier.pop() {
        for &(pid, ppid, child_started) in rows {
            // A process cannot start before its parent: a younger holder of a reused parent pid
            // is not that process's parent.
            let predates = matches!((child_started, parent_started), (Some(child), Some(parent)) if child < parent);
            if ppid == parent
                && pid != parent
                && pid != root
                && !predates
                && !found.iter().any(|m| m.pid == pid)
            {
                found.push(Member {
                    pid,
                    started: child_started,
                });
                frontier.push((pid, child_started));
            }
        }
    }
    found
}

/// The members still running as the same process.
pub fn alive(members: &[Member]) -> Vec<Member> {
    if members.is_empty() {
        return Vec::new();
    }
    alive_in(members, &rows())
}

fn alive_in(members: &[Member], rows: &[(u32, u32, Option<Stamp>)]) -> Vec<Member> {
    members
        .iter()
        .copied()
        .filter(|member| {
            rows.iter()
                .any(|row| row.0 == member.pid && row.2 == member.started)
        })
        .collect()
}

/// Asks (`force` false) or forces (`force` true) every member still running to end. Windows
/// has no request a console-less process must honour, so there only the forced end acts.
pub fn end(members: &[Member], force: bool) {
    for member in alive(members) {
        end_one(member.pid, force);
    }
}

#[cfg(unix)]
fn end_one(pid: u32, force: bool) {
    if pid <= 1 {
        return;
    }
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: plain syscall on a pid the listing showed as this member a moment ago.
    unsafe { libc::kill(pid as libc::pid_t, signal) };
}

#[cfg(windows)]
fn end_one(pid: u32, force: bool) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    if !force || pid == 0 {
        return;
    }
    // SAFETY: OpenProcess returns null or a handle this function closes.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_follows_parents_and_skips_a_reused_parent_pid() {
        // 10 is the pane; 11 its child; 12 a grandchild; 13 claims parent 11 but started before
        // it (11's pid was reused); 20 belongs to another pane.
        let rows = [
            (10, 1, Some(100)),
            (11, 10, Some(110)),
            (12, 11, Some(120)),
            (13, 11, Some(105)),
            (20, 1, Some(90)),
            (21, 20, Some(95)),
        ];
        let mut pids: Vec<u32> = descendants_in(10, &rows).iter().map(|m| m.pid).collect();
        pids.sort_unstable();
        assert_eq!(pids, vec![11, 12]);
    }

    #[test]
    fn a_member_whose_pid_came_back_as_another_process_is_not_alive() {
        let members = descendants_in(
            10,
            &[(10, 1, Some(100)), (11, 10, Some(110)), (12, 10, Some(111))],
        );
        let later = [(11, 1, Some(110)), (12, 1, Some(500))];
        let alive: Vec<u32> = alive_in(&members, &later).iter().map(|m| m.pid).collect();
        assert_eq!(alive, vec![11]);
    }
}
