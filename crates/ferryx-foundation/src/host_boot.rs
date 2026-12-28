//! Host boot time, used as positive exit evidence for persisted local sessions.
//!
//! A persisted session's `daemonEpoch` is the owning daemon's start wall-clock in ms.
//! If that epoch predates the host boot time, the daemon (and every PTY it owned)
//! cannot still be alive.

/// QA-only override of the reported boot time (daemon-lifetime harness Q14 simulates a host
/// reboot without rebooting). Honored only in a `local-split-qa` build and only while the QA
/// marker [`QA_RUN_ID_ENV`] is set, the same marker the harness exports on mac, linux and windows.
pub const QA_HOST_BOOT_TIME_ENV: &str = "FERRYX_QA_HOST_BOOT_TIME_MS";
/// The cross-platform QA run marker (scripts/qa/daemon-lifetime/lib/guards.mjs isolationEnv).
pub const QA_RUN_ID_ENV: &str = "FERRYX_QA_RUN_ID";

/// Host boot time in milliseconds since the UNIX epoch, or `None` when unavailable.
pub fn host_boot_time_ms() -> Option<u64> {
    #[cfg(feature = "local-split-qa")]
    {
        let run_id = std::env::var(QA_RUN_ID_ENV).ok();
        let value = std::env::var(QA_HOST_BOOT_TIME_ENV).ok();
        if let Some(boot_ms) = qa_host_boot_override(run_id.as_deref(), value.as_deref()) {
            tracing::info!(boot_ms, "QA host boot time override applied");
            return Some(boot_ms);
        }
    }
    imp::host_boot_time_ms()
}

/// The QA boot-time override from the marker and override values: `None` outside a
/// `local-split-qa` build, without a non-empty QA run marker, or for an unparsable value.
pub fn qa_host_boot_override(run_id: Option<&str>, value: Option<&str>) -> Option<u64> {
    if !cfg!(any(feature = "local-split-qa", feature = "test-support")) {
        return None;
    }
    if !matches!(run_id, Some(id) if !id.trim().is_empty()) {
        return None;
    }
    value?.trim().parse().ok()
}

/// Parses the `btime <secs>` line of `/proc/stat` and returns it in milliseconds.
pub fn parse_proc_stat_btime(contents: &str) -> Option<u64> {
    contents.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "btime" {
            return None;
        }
        let secs: u64 = fields.next()?.parse().ok()?;
        if fields.next().is_some() {
            return None;
        }
        secs.checked_mul(1000)
    })
}

/// macOS prints this as `{ sec = 1759..., usec = 0 } Thu Jan  1 ...`.
pub fn parse_boottime_secs(text: &str) -> Option<u64> {
    text.split("sec = ")
        .nth(1)?
        .split(',')
        .next()?
        .trim()
        .parse::<u64>()
        .ok()
}

#[cfg(target_os = "macos")]
mod imp {
    pub(super) fn host_boot_time_ms() -> Option<u64> {
        let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
        let mut boot = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of::<libc::timeval>();
        // SAFETY: `mib` names a valid sysctl, `boot` is a properly sized and aligned
        // out-buffer whose size is passed in `size`; no new value is written.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                (&mut boot as *mut libc::timeval).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size != std::mem::size_of::<libc::timeval>() || boot.tv_sec <= 0 {
            return None;
        }
        let secs = u64::try_from(boot.tv_sec).ok()?;
        let usec = u64::try_from(boot.tv_usec).ok()?;
        secs.checked_mul(1000)?.checked_add(usec / 1000)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    pub(super) fn host_boot_time_ms() -> Option<u64> {
        let contents = std::fs::read_to_string("/proc/stat").ok()?;
        super::parse_proc_stat_btime(&contents)
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::time::{SystemTime, UNIX_EPOCH};

    pub(super) fn host_boot_time_ms() -> Option<u64> {
        let now_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_millis(),
        )
        .ok()?;
        // SAFETY: GetTickCount64 takes no arguments and has no preconditions.
        let uptime_ms = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
        Some(now_ms.saturating_sub(uptime_ms))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod imp {
    pub(super) fn host_boot_time_ms() -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROC_STAT_SAMPLE: &str = "cpu  10132153 290696 3084719 46828483 16683 0 25195 0 0 0
cpu0 1393280 32966 572056 13343292 6130 0 17875 0 0 0
cpu1 1335860 31930 474920 13466355 4227 0 2402 0 0 0
intr 1462898 41 9 0 0 0 0 0 0 1 0 0 0 0 0 0 0
ctxt 115315
btime 1769212345
processes 2289
procs_running 1
procs_blocked 0
softirq 1277516 0 362035 0 104 46281 0 2 340871 0 528223
";

    #[test]
    fn parses_btime_from_realistic_proc_stat() {
        assert_eq!(
            parse_proc_stat_btime(PROC_STAT_SAMPLE),
            Some(1_769_212_345_000)
        );
    }

    #[test]
    fn missing_btime_yields_none() {
        let sample = "cpu  1 2 3 4\nctxt 115315\nprocesses 2289\n";
        assert_eq!(parse_proc_stat_btime(sample), None);
    }

    #[test]
    fn malformed_btime_yields_none() {
        assert_eq!(parse_proc_stat_btime("btime notanumber\n"), None);
        assert_eq!(parse_proc_stat_btime("btime\n"), None);
        assert_eq!(parse_proc_stat_btime("btime -5\n"), None);
        assert_eq!(parse_proc_stat_btime("btime 12 34\n"), None);
    }

    #[test]
    fn qa_boot_override_is_ignored_without_the_qa_marker() {
        assert_eq!(qa_host_boot_override(None, Some("1769212345000")), None);
        assert_eq!(qa_host_boot_override(Some(""), Some("1769212345000")), None);
        assert_eq!(
            qa_host_boot_override(Some("   "), Some("1769212345000")),
            None
        );
    }

    #[test]
    fn qa_boot_override_applies_with_the_marker_only_in_qa_builds() {
        let expected = if cfg!(any(feature = "local-split-qa", feature = "test-support")) {
            Some(1_769_212_345_000)
        } else {
            None
        };
        assert_eq!(
            qa_host_boot_override(Some("20261024t120000z"), Some(" 1769212345000 ")),
            expected
        );
        assert_eq!(qa_host_boot_override(Some("20261024t120000z"), None), None);
        assert_eq!(
            qa_host_boot_override(Some("20261024t120000z"), Some("soon")),
            None
        );
        assert_eq!(
            qa_host_boot_override(Some("20261024t120000z"), Some("-5")),
            None
        );
    }

    /// Cross-checks the sysctl read against the independent `sysctl -n kern.boottime` text.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_boot_time_matches_sysctl_command() {
        let output = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.boottime"])
            .output()
            .expect("run sysctl");
        let text = String::from_utf8_lossy(&output.stdout);
        let secs = parse_boottime_secs(&text).expect("parse kern.boottime");
        let boot = host_boot_time_ms().expect("boot time");
        assert_eq!(
            boot / 1000,
            secs,
            "sysctl read {boot} ms vs kern.boottime {secs} s"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn host_boot_time_is_recent_past() {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_millis() as u64;
        let boot = host_boot_time_ms().expect("boot time available on this platform");
        assert!(boot < now_ms, "boot {boot} must precede now {now_ms}");
        let four_hundred_days_ms = 400 * 24 * 60 * 60 * 1000;
        assert!(
            boot > now_ms - four_hundred_days_ms,
            "boot {boot} older than 400 days before now {now_ms}"
        );
    }
}
