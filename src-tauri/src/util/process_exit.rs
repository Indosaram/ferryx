//! Event-driven observation of a process exit, shared by the PTY lifecycle and the Git descendant
//! drain. An observation never reaps: whoever owns the process still collects its status.
//!
//! - Linux: `pidfd_open`, readable once the process has terminated.
//! - macOS: a kqueue holding `EVFILT_PROC NOTE_EXIT`, readable once the exit is posted.
//! - Windows: `RegisterWaitForSingleObject` on a `SYNCHRONIZE` handle to the process.
use std::io;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::{FromRawFd, OwnedFd};

#[cfg(target_os = "macos")]
pub(crate) fn subscribe(pid: i32) -> io::Result<Option<OwnedFd>> {
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let event = libc::kevent {
        ident: pid as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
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
pub(crate) fn subscribe(pid: i32) -> io::Result<Option<OwnedFd>> {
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

/// What registering an exit observation found.
pub(crate) enum ExitObservation {
    Watch(ExitWatch),
    /// Darwin refuses a watch on a process that is already exiting (`ESRCH`).
    Exited,
    /// No event source on this host (a Linux kernel without `pidfd_open`): the caller polls.
    Unsupported,
}

/// A registered exit observation. Once the process has exited every `exited()` returns at once.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) struct ExitWatch(tokio::io::unix::AsyncFd<OwnedFd>);

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ExitWatch {
    /// The caller guarantees `pid` cannot be reused meanwhile (an unreaped child). Needs a runtime.
    pub(crate) fn observe(pid: u32) -> io::Result<ExitObservation> {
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
    pub(crate) async fn exited(&self) -> io::Result<()> {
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

    pub(crate) struct ExitWatch {
        signal: Arc<Signal>,
        wait: HANDLE,
        process: HANDLE,
    }

    // The handles are only unregistered and closed, which the kernel allows from any thread.
    unsafe impl Send for ExitWatch {}
    unsafe impl Sync for ExitWatch {}

    impl ExitWatch {
        /// The caller holds the child's own handle, so the PID cannot name another process.
        pub(crate) fn observe(pid: u32) -> io::Result<ExitObservation> {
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

        pub(crate) async fn exited(&self) -> io::Result<()> {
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
pub(crate) use windows::ExitWatch;

/// No exit event on this platform; every observation is `Unsupported`.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(crate) struct ExitWatch(std::convert::Infallible);

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
impl ExitWatch {
    pub(crate) fn observe(_pid: u32) -> io::Result<ExitObservation> {
        Ok(ExitObservation::Unsupported)
    }

    pub(crate) async fn exited(&self) -> io::Result<()> {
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
