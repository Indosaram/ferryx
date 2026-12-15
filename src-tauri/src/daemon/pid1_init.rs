//! A minimal init for a daemon started as PID 1 (`docker run ... ferryx-cli --daemon`).
//!
//! In a container without `--init`, the daemon is PID 1, so every orphan in the namespace is
//! reparented to it: PTY grandchildren, detached build scripts, `ferryx-cli exec` runs. The daemon
//! only waits for the children it spawned itself, so each orphan that exits stays a zombie until
//! the container stops (bb0 accumulated 16,663 of them in twelve days).
//!
//! Instead, PID 1 forks before any thread exists. The child is the daemon and continues the normal
//! startup; PID 1 stays behind as an init that reaps every exited process and forwards termination
//! signals. In-place daemon upgrades exec inside the child, and a handover successor is
//! reparented to this init when its predecessor exits, so the init exits only when no process
//! is left. It then reports the daemon's exit status, which is what a container runtime reads.

/// Runs the init when this process is PID 1 on Linux and returns its exit code; returns `None`
/// in the forked daemon child and everywhere else, where the caller continues as the daemon.
pub fn run_if_pid1() -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        linux::run_if_pid1()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::mem::MaybeUninit;

    /// Signals the init passes on instead of acting on itself.
    const FORWARDED: [libc::c_int; 6] = [
        libc::SIGTERM,
        libc::SIGINT,
        libc::SIGHUP,
        libc::SIGQUIT,
        libc::SIGUSR1,
        libc::SIGUSR2,
    ];

    pub(super) fn run_if_pid1() -> Option<i32> {
        // SAFETY: getpid has no preconditions.
        if unsafe { libc::getpid() } != 1 {
            return None;
        }
        // fork() is only sound while this process has one thread.
        let threads = std::fs::read_dir("/proc/self/task")
            .map(Iterator::count)
            .unwrap_or(0);
        if threads != 1 {
            eprintln!(
                "Ferryx daemon: running as PID 1 with {threads} threads; orphaned processes will \
                 not be reaped. Start the container with --init."
            );
            return None;
        }
        // SAFETY: plain libc signal-set calls on stack storage; single-threaded per the check above.
        let (all, previous) = unsafe {
            let mut all = MaybeUninit::<libc::sigset_t>::uninit();
            let mut previous = MaybeUninit::<libc::sigset_t>::uninit();
            libc::sigfillset(all.as_mut_ptr());
            libc::sigprocmask(libc::SIG_BLOCK, all.as_ptr(), previous.as_mut_ptr());
            (all.assume_init(), previous.assume_init())
        };
        // SAFETY: single-threaded; the child only restores its signal mask before returning.
        match unsafe { libc::fork() } {
            -1 => {
                // SAFETY: restores the mask saved above.
                unsafe { libc::sigprocmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut()) };
                eprintln!(
                    "Ferryx daemon: fork for the PID 1 init failed ({}); orphaned processes will \
                     not be reaped",
                    std::io::Error::last_os_error()
                );
                None
            }
            0 => {
                // SAFETY: restores the mask saved above.
                unsafe { libc::sigprocmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut()) };
                None
            }
            daemon => Some(supervise(daemon, &all)),
        }
    }

    /// Reaps every exited process and forwards termination signals until no process is left.
    fn supervise(daemon: libc::pid_t, all: &libc::sigset_t) -> i32 {
        let mut daemon_alive = true;
        let mut exit_code = 0;
        let timeout = libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        loop {
            // SAFETY: waits on the signals blocked in `run_if_pid1`; `info` is written by the call.
            let signal = unsafe {
                let mut info = MaybeUninit::<libc::siginfo_t>::uninit();
                libc::sigtimedwait(all, info.as_mut_ptr(), &timeout)
            };
            if FORWARDED.contains(&signal) {
                // The daemon decides how to stop its sessions; once it is gone the signal is a
                // container stop, so it goes to every process still in the namespace.
                let target = if daemon_alive { daemon } else { -1 };
                // SAFETY: kill has no memory preconditions.
                unsafe { libc::kill(target, signal) };
            }
            loop {
                let mut status = 0;
                // SAFETY: `status` is a valid out-pointer.
                let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
                if pid == 0 {
                    break;
                }
                if pid < 0 {
                    // ECHILD: nothing is left to supervise.
                    return exit_code;
                }
                if pid == daemon {
                    daemon_alive = false;
                    exit_code = if libc::WIFEXITED(status) {
                        libc::WEXITSTATUS(status)
                    } else {
                        128 + libc::WTERMSIG(status)
                    };
                }
            }
        }
    }
}
