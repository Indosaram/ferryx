//! Exit observations, not waitpid/reaping of nonchildren. All membership is
//! checked against the unreaped leader's PGID; signals remain group-only.
use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    time::Instant,
};

#[cfg(target_os = "macos")]
pub(super) fn members(group: i32) -> io::Result<Vec<i32>> {
    let mut pids = vec![0i32; 65536];
    let bytes = unsafe {
        libc::proc_listpids(
            2,
            group as u32,
            pids.as_mut_ptr().cast(),
            (pids.len() * 4) as i32,
        )
    };
    if bytes < 0 {
        return Err(io::Error::last_os_error());
    }
    if bytes as usize >= pids.len() * 4 {
        return Err(io::Error::other("Git group inventory exceeded limit"));
    }
    let mut result = Vec::new();
    for pid in pids.into_iter().take(bytes as usize / 4).filter(|p| *p > 0) {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        if unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        } != size
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(error);
        }
        if info.pbi_pgid == group as u32 && info.pbi_status != libc::SZOMB {
            result.push(pid);
        }
    }
    Ok(result)
}

#[cfg(target_os = "linux")]
/// A process that exits while `/proc` is being scanned is simply no longer a member: the
/// kernel reports that either as a vanished directory (`ENOENT`) or, when the task is torn
/// down between the directory read and the `stat` read, as `ESRCH`. Failing the inventory on
/// either would turn a normal exit into a failed Git command.
fn process_vanished(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::NotFound) || error.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(target_os = "linux")]
pub(super) fn members(group: i32) -> io::Result<Vec<i32>> {
    let mut result = Vec::new();
    // Linux exposes no group-specific inventory syscall. Inspect stat only;
    // never traverse ancestry or signal any enumerated PID.
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        let stat = match std::fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(e) if process_vanished(&e) => continue,
            Err(e) => return Err(e),
        };
        let fields: Vec<_> = stat
            .rsplit_once(") ")
            .ok_or_else(|| io::Error::other("invalid proc stat"))?
            .1
            .split_whitespace()
            .collect();
        if fields.get(2).and_then(|s| s.parse::<i32>().ok()) == Some(group)
            && !matches!(fields[0], "Z" | "X")
        {
            result.push(pid);
        }
    }
    Ok(result)
}

pub(super) use ferryx_foundation::util::process_exit::subscribe;

pub(super) fn wait(fd: OwnedFd, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "Git descendant exit deadline")
            })?;
        #[cfg(target_os = "macos")]
        let count = {
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            let timeout = libc::timespec {
                tv_sec: remaining.as_secs() as _,
                tv_nsec: remaining.subsec_nanos() as _,
            };
            unsafe { libc::kevent(fd.as_raw_fd(), std::ptr::null(), 0, &mut event, 1, &timeout) }
        };
        #[cfg(target_os = "linux")]
        let count = {
            let mut event = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                libc::poll(
                    &mut event,
                    1,
                    remaining.as_millis().max(1).min(i32::MAX as u128) as i32,
                )
            }
        };
        if count > 0 {
            return Ok(());
        }
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Git descendant exit deadline",
            ));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_member_that_exits_mid_scan_is_not_a_drain_failure() {
        // `/proc/<pid>/stat` answers ESRCH when the task is torn down between the directory
        // read and the stat read, and ENOENT once the directory entry is gone. Both mean the
        // member simply left; treating either as an inventory failure failed the whole Git
        // command with "IO error: No such process (os error 3)".
        assert!(process_vanished(&io::Error::from_raw_os_error(libc::ESRCH)));
        assert!(process_vanished(&io::Error::from(io::ErrorKind::NotFound)));
        // A real inventory failure must still reach the caller.
        assert!(!process_vanished(&io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(!process_vanished(&io::Error::from_raw_os_error(
            libc::EMFILE
        )));
    }
}
