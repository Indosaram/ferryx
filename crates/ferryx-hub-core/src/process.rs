//! Queries about other processes of this machine.

/// Whether a process with this pid currently exists. A direct, non-blocking OS query (no
/// child process, no shell), safe to call on the async runtime. pid 0 is never live.
/// An answer the OS cannot give errs toward live: a lease holder is never abandoned on a guess.
///
/// Unix: signal 0 tests existence without delivering a signal. EPERM means the pid exists
/// but belongs to another user, which is still a live owner; any other failure is gone.
///
/// Windows: the process object is opened for `SYNCHRONIZE` and waited on with a zero timeout:
/// live while unsignaled, gone once signaled (it exited; the object outlives the exit while any
/// handle is open). `OpenProcess` failing with `ERROR_INVALID_PARAMETER` means no such pid;
/// every other failure (`ERROR_ACCESS_DENIED`: another account's process) is reported live.
///
/// Other targets have no query and report every pid gone.
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: kill with signal 0 performs only the existence and permission check.
        let result = unsafe { sys::kill(pid, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(windows)]
    {
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const ERROR_INVALID_PARAMETER: u32 = 87;
        const WAIT_OBJECT_0: u32 = 0;
        // SAFETY: OpenProcess returns a handle or null; it is closed exactly once below and
        // never escapes this block.
        let handle = unsafe { sys::OpenProcess(SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            // SAFETY: reads this thread's last error right after the failed call.
            return unsafe { sys::GetLastError() } != ERROR_INVALID_PARAMETER;
        }
        // SAFETY: a zero timeout never blocks; the handle is valid until CloseHandle.
        let signaled = unsafe { sys::WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
        // SAFETY: closes the handle opened above.
        unsafe { sys::CloseHandle(handle) };
        !signaled
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

#[cfg(unix)]
mod sys {
    unsafe extern "C" {
        pub fn kill(pid: i32, sig: i32) -> i32;
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        pub fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
        pub fn GetLastError() -> u32;
    }
}
