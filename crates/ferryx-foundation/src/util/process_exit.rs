//! Event-driven observation of a process exit, shared by the PTY lifecycle and the Git descendant
//! drain. An observation never reaps: whoever owns the process still collects its status.
//!
//! - Linux: `pidfd_open`, readable once the process has terminated.
//! - macOS: a kqueue holding `EVFILT_PROC NOTE_EXIT`, readable once the exit is posted.
//! - Windows: `RegisterWaitForSingleObject` on a `SYNCHRONIZE` handle to the process.
use std::io;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

#[cfg(target_os = "macos")]
pub fn subscribe(pid: i32) -> io::Result<Option<OwnedFd>> {
    subscribe_to(pid, libc::NOTE_EXIT)
}

#[cfg(target_os = "macos")]
fn subscribe_to(pid: i32, fflags: u32) -> io::Result<Option<OwnedFd>> {
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let event = libc::kevent {
        ident: pid as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    if unsafe { libc::kevent(raw, &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(error);
    }
    Ok(Some(fd))
}

/// Kernel answers that mean "no pidfd observation exists", never "the drain
/// failed": `ESRCH` for a leader that is already gone, `ENOSYS` on kernels
/// older than 5.3, and `EINVAL` when the kernel rejects the call itself.
/// `subscribe` reports those as `Ok(None)` so the caller keeps draining through
/// the `/proc` inventory in `members` instead of failing the whole command.
#[cfg(target_os = "linux")]
fn pidfd_unobservable(errno: i32) -> bool {
    matches!(errno, libc::ESRCH | libc::ENOSYS | libc::EINVAL)
}

#[cfg(target_os = "linux")]
pub fn subscribe(pid: i32) -> io::Result<Option<OwnedFd>> {
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if raw < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error().is_some_and(pidfd_unobservable) {
            return Ok(None);
        }
        return Err(error);
    }
    Ok(Some(unsafe { OwnedFd::from_raw_fd(raw) }))
}

/// Reads how a process ended without being its parent and without reaping it. Registered while the
/// process runs, so the status belongs to that process even after its PID is reused.
///
/// - Linux 6.15: `PIDFD_GET_INFO` on a pidfd keeps the status once the real parent has reaped.
/// - macOS: `NOTE_EXITSTATUS`, granted for any process this one may signal.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub struct ExitStatusWatch(OwnedFd);

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ExitStatusWatch {
    /// `None` when the process is already gone or this host cannot observe it.
    pub fn observe(pid: u32) -> io::Result<Option<Self>> {
        #[cfg(target_os = "macos")]
        let fd = subscribe_to(pid as i32, libc::NOTE_EXIT | libc::NOTE_EXITSTATUS)?;
        #[cfg(target_os = "linux")]
        let fd = subscribe(pid as i32)?;
        Ok(fd.map(Self))
    }

    /// The raw `wait` status; `Ok(None)` while the kernel has not published it, an error when it
    /// never will. The status is handed out once.
    #[cfg(target_os = "macos")]
    pub fn status(&self) -> io::Result<Option<i32>> {
        // SAFETY: a zeroed kevent is a valid out buffer for the one event asked for.
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        let now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `event` and `now` outlive the call, which returns without blocking.
        let ready = unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                std::ptr::null(),
                0,
                &mut event,
                1,
                &now,
            )
        };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        if ready == 0 {
            return Ok(None);
        }
        if event.fflags & libc::NOTE_EXITSTATUS == 0 {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(Some((event.data & 0xffff) as i32))
    }

    /// The raw `wait` status; `Ok(None)` while the kernel has not published it, an error when it
    /// never will.
    #[cfg(target_os = "linux")]
    pub fn status(&self) -> io::Result<Option<i32>> {
        // SAFETY: `pidfd_info` is plain integers, for which zero is valid.
        let mut info: libc::pidfd_info = unsafe { std::mem::zeroed() };
        info.mask = u64::from(libc::PIDFD_INFO_EXIT);
        // SAFETY: the request encodes the size of `info`, which outlives the call.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), libc::PIDFD_GET_INFO, &mut info) } < 0 {
            let error = io::Error::last_os_error();
            // The process is between its exit and its reap.
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(None);
            }
            return Err(error);
        }
        if info.mask & u64::from(libc::PIDFD_INFO_EXIT) != 0 {
            return Ok(Some(info.exit_code));
        }
        if info.mask & u64::from(libc::PIDFD_INFO_PID) != 0 {
            return Ok(None);
        }
        // Reaped, and the kernel kept no status.
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// No source of another process's status on this platform.
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
pub struct ExitStatusWatch(std::convert::Infallible);

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
impl ExitStatusWatch {
    pub fn observe(_pid: u32) -> io::Result<Option<Self>> {
        Ok(None)
    }

    pub fn status(&self) -> io::Result<Option<i32>> {
        match self.0 {}
    }
}

/// What registering an exit observation found.
pub enum ExitObservation {
    Watch(ExitWatch),
    /// Darwin refuses a watch on a process that is already exiting (`ESRCH`).
    Exited,
    /// No event source on this host (a Linux kernel without `pidfd_open`): the caller polls.
    Unsupported,
}

/// A registered exit observation. Once the process has exited every `exited()` returns at once.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub struct ExitWatch(tokio::io::unix::AsyncFd<OwnedFd>);

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ExitWatch {
    /// The caller guarantees `pid` cannot be reused meanwhile (an unreaped child). Needs a runtime.
    pub fn observe(pid: u32) -> io::Result<ExitObservation> {
        let Some(fd) = subscribe(pid as i32)? else {
            // A pidfd works on a zombie, so on Linux `None` can only mean no pidfd support.
            return Ok(if cfg!(target_os = "macos") {
                ExitObservation::Exited
            } else {
                ExitObservation::Unsupported
            });
        };
        let fd = tokio::io::unix::AsyncFd::with_interest(fd, tokio::io::Interest::READABLE)?;
        Ok(ExitObservation::Watch(Self(fd)))
    }

    /// Readiness is never cleared, so later callers return at once.
    pub async fn exited(&self) -> io::Result<()> {
        self.0.readable().await.map(|_| ())
    }
}

#[cfg(windows)]
mod windows {
    use super::{io, ExitObservation};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const INFINITE: u32 = u32::MAX;
    const WT_EXECUTEONLYONCE: u32 = 0x0000_0008;

    type WaitCallback = unsafe extern "system" fn(*mut c_void, u8);

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> HANDLE;
        fn RegisterWaitForSingleObject(
            wait: *mut HANDLE,
            object: HANDLE,
            callback: Option<WaitCallback>,
            context: *const c_void,
            milliseconds: u32,
            flags: u32,
        ) -> i32;
        fn UnregisterWaitEx(wait: HANDLE, completion: HANDLE) -> i32;
    }

    struct Signal {
        exited: AtomicBool,
        notify: tokio::sync::Notify,
    }

    unsafe extern "system" fn on_exit(context: *mut c_void, _timed_out: u8) {
        // SAFETY: `context` is the `Signal` the owning `ExitWatch` keeps alive until
        // `UnregisterWaitEx` has waited out every callback.
        let signal = unsafe { &*(context as *const Signal) };
        signal.exited.store(true, Ordering::Release);
        signal.notify.notify_waiters();
    }

    pub struct ExitWatch {
        signal: Arc<Signal>,
        wait: HANDLE,
        process: HANDLE,
    }

    // The handles are only unregistered and closed, which the kernel allows from any thread.
    unsafe impl Send for ExitWatch {}
    unsafe impl Sync for ExitWatch {}

    impl ExitWatch {
        /// The caller holds the child's own handle, so the PID cannot name another process.
        pub fn observe(pid: u32) -> io::Result<ExitObservation> {
            let process = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
            if process.is_null() {
                return Err(io::Error::last_os_error());
            }
            let signal = Arc::new(Signal {
                exited: AtomicBool::new(false),
                notify: tokio::sync::Notify::new(),
            });
            let mut wait: HANDLE = std::ptr::null_mut();
            if unsafe {
                RegisterWaitForSingleObject(
                    &mut wait,
                    process,
                    Some(on_exit),
                    Arc::as_ptr(&signal).cast(),
                    INFINITE,
                    WT_EXECUTEONLYONCE,
                )
            } == 0
            {
                let error = io::Error::last_os_error();
                unsafe { CloseHandle(process) };
                return Err(error);
            }
            Ok(ExitObservation::Watch(Self {
                signal,
                wait,
                process,
            }))
        }

        pub async fn exited(&self) -> io::Result<()> {
            loop {
                let notified = self.signal.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.signal.exited.load(Ordering::Acquire) {
                    return Ok(());
                }
                notified.await;
            }
        }
    }

    impl Drop for ExitWatch {
        fn drop(&mut self) {
            // INVALID_HANDLE_VALUE waits out a callback in flight, so `signal` outlives it.
            unsafe {
                UnregisterWaitEx(self.wait, -1isize as HANDLE);
                CloseHandle(self.process);
            }
        }
    }
}

#[cfg(windows)]
pub use windows::ExitWatch;

/// No exit event on this platform; every observation is `Unsupported`.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub struct ExitWatch(std::convert::Infallible);

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
impl ExitWatch {
    pub fn observe(_pid: u32) -> io::Result<ExitObservation> {
        Ok(ExitObservation::Unsupported)
    }

    pub async fn exited(&self) -> io::Result<()> {
        match self.0 {}
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn pidfd_absence_is_not_a_drain_failure() {
        // Kernels older than 5.3 answer ENOSYS, kernels that reject the call
        // itself answer EINVAL, and a leader already gone answers ESRCH. Each
        // reads as "no watch", so the caller keeps its /proc inventory path.
        assert!(pidfd_unobservable(libc::ENOSYS));
        assert!(pidfd_unobservable(libc::EINVAL));
        assert!(pidfd_unobservable(libc::ESRCH));
        // Genuine observation failures must still reach the caller.
        assert!(!pidfd_unobservable(libc::EMFILE));
        assert!(!pidfd_unobservable(libc::EPERM));
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn an_exit_wakes_the_watch_without_reaping_the_child() {
        #[cfg(unix)]
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "read _; exit 3"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn child");
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/c", "set /p _="])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn child");
        let ExitObservation::Watch(watch) = ExitWatch::observe(child.id()).expect("observe") else {
            panic!("a live child must be observable by event");
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(50), watch.exited())
                .await
                .is_err(),
            "a live child must not read as exited"
        );
        // Closing stdin ends the child, so the exit lands after the watch is armed.
        drop(child.stdin.take());
        tokio::time::timeout(Duration::from_secs(60), watch.exited())
            .await
            .expect("the exit must wake the watch")
            .expect("watch error");
        tokio::time::timeout(Duration::from_millis(50), watch.exited())
            .await
            .expect("an exited watch stays ready")
            .expect("watch error");
        // The watch never collected the status: the owner still reads the child's own code.
        let status = child.wait().expect("reap");
        #[cfg(unix)]
        assert_eq!(status.code(), Some(3), "the status is still the owner's");
        #[cfg(windows)]
        assert!(status.code().is_some(), "the status is still the owner's");
    }
}
