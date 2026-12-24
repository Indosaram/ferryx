//! Terminal preferences live in `ferryx-terminal-types`; the scrollback budget also reads this
//! machine's memory, which only the daemon side knows.

use std::env;

pub use ferryx_terminal_types::preferences::*;

/// The configured `(budget_bytes, min_session_bytes)`: the environment overrides first, then the
/// default for this machine's physical memory ([`default_scrollback_budget`]). Both values are
/// configuration, so the admission limit `budget / min` moves with them without a rebuild.
pub fn configured_scrollback_budget() -> (usize, usize) {
    let budget = env::var(SCROLLBACK_BUDGET_ENV).ok();
    let min = env::var(MIN_SESSION_HISTORY_ENV).ok();
    let default = default_scrollback_budget(physical_memory_bytes());
    scrollback_budget_with_default((budget.as_deref(), min.as_deref()), default)
}

/// This machine's physical memory, read once per process (`hw.memsize`, `/proc/meminfo`
/// `MemTotal`, `GlobalMemoryStatusEx`); `None` where it cannot be read. A kernel query or a
/// procfs read, never disk I/O, so it is safe on any thread.
pub fn physical_memory_bytes() -> Option<u64> {
    static TOTAL: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *TOTAL.get_or_init(physical_memory)
}

#[cfg(target_os = "linux")]
fn physical_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib = value.split_whitespace().next()?.parse::<u64>().ok()?;
    Some(kib.saturating_mul(1024))
}

#[cfg(target_os = "macos")]
fn physical_memory() -> Option<u64> {
    let mut value = 0u64;
    let mut size = std::mem::size_of::<u64>();
    // SAFETY: `value` is writable for `size` bytes and no new value is set.
    let result = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut value as *mut u64).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && size == std::mem::size_of::<u64>()).then_some(value)
}

#[cfg(windows)]
fn physical_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data; all-zero is a valid value.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `status` is a valid out-pointer whose `dwLength` is set.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullTotalPhys)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn physical_memory() -> Option<u64> {
    None
}
