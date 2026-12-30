//! The macOS process listing the foreground observer classifies panes against: one
//! `sysctl(KERN_PROC_ALL)`, the call `ps` itself makes, instead of a `ps` fork. libproc's
//! `proc_pidinfo` would need one call per process and refuses the controlling terminal of
//! another user's process, which this table carries for every row.
use super::Process;
use std::os::unix::fs::MetadataExt;

/// `struct kinfo_proc` (`<sys/sysctl.h>`), which libc does not bind: its size and the offsets
/// of the fields read here, identical on arm64 and x86_64 (measured with `offsetof`).
const KINFO_PROC_SIZE: usize = 648;
/// `kp_proc.p_starttime` (`struct timeval`: 64-bit seconds, then 32-bit microseconds), the
/// first member of `kp_proc`'s leading union.
const P_STARTTIME: usize = 0;
/// `kp_proc.p_stat`, one byte, and its value for a process nobody has reaped yet.
const P_STAT: usize = 36;
const SZOMB: u8 = 5;
/// `kp_proc.p_pid`.
const P_PID: usize = 40;
/// `kp_proc.p_comm`, `MAXCOMLEN + 1` bytes.
const P_COMM: usize = 243;
const P_COMM_LEN: usize = 17;
/// `kp_eproc.e_ppid`, `kp_eproc.e_pgid` and `kp_eproc.e_tdev`.
const E_PPID: usize = 560;
const E_PGID: usize = 564;
const E_TDEV: usize = 572;
/// `e_tdev` of a process without a controlling terminal (`NODEV`).
const NO_TERMINAL: i32 = -1;

/// Every process: pid, parent, process group and controlling terminal. The command line is
/// read later, only for the rows a classification inspects.
pub(super) fn sample() -> std::io::Result<Vec<Process>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    loop {
        let mut len: libc::size_t = 0;
        // SAFETY: a size probe with a null buffer.
        let probed = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if probed != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Room for processes started between the probe and the read.
        len += len / 8 + 16 * KINFO_PROC_SIZE;
        let mut buffer = vec![0u8; len];
        // SAFETY: `buffer` holds `len` bytes; the kernel writes at most that many and stores
        // the written length back in `len`.
        let read = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buffer.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if read != 0 {
            let error = std::io::Error::last_os_error();
            // The table outgrew the slack: probe again.
            if error.raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return Err(error);
        }
        if len % KINFO_PROC_SIZE != 0 {
            return Err(std::io::Error::other(format!(
                "KERN_PROC_ALL returned {len} bytes, not a whole number of {KINFO_PROC_SIZE}-byte records"
            )));
        }
        buffer.truncate(len);
        return Ok(buffer.chunks_exact(KINFO_PROC_SIZE).map(process).collect());
    }
}

/// One process's row as the kernel shows it now (`KERN_PROC_PID`), `None` once it is gone.
pub(super) fn row(pid: u32) -> Option<Process> {
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        libc::c_int::try_from(pid).ok()?,
    ];
    let mut record = vec![0u8; KINFO_PROC_SIZE];
    let mut len: libc::size_t = KINFO_PROC_SIZE;
    // SAFETY: `record` holds one kinfo_proc; the kernel writes at most `len` bytes.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            record.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // A pid with no process reads as success with nothing written.
    (read == 0 && len == KINFO_PROC_SIZE).then(|| process(&record))
}

fn field(record: &[u8], offset: usize) -> i32 {
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&record[offset..offset + 4]);
    i32::from_ne_bytes(bytes)
}

fn process(record: &[u8]) -> Process {
    let id = |offset| u32::try_from(field(record, offset)).ok();
    let tty = field(record, E_TDEV);
    let mut seconds = [0u8; 8];
    seconds.copy_from_slice(&record[P_STARTTIME..P_STARTTIME + 8]);
    let seconds = u64::try_from(i64::from_ne_bytes(seconds)).ok();
    let micros = u64::try_from(field(record, P_STARTTIME + 8)).ok();
    let comm = &record[P_COMM..P_COMM + P_COMM_LEN];
    let comm = &comm[..comm
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(comm.len())];
    Process {
        pid: id(P_PID),
        parent: id(E_PPID),
        pgid: id(E_PGID),
        // dev_t is 32 bits here; widen it unsigned so it compares with `pane_tty`.
        tty: (tty != NO_TERMINAL).then_some(u64::from(tty as u32)),
        name: String::from_utf8_lossy(comm).into_owned(),
        started: seconds
            .zip(micros)
            .map(|(seconds, micros)| seconds * 1_000_000 + micros),
        exited: record[P_STAT] == SZOMB,
        command: std::sync::OnceLock::new(),
    }
}

/// The process's command line (`KERN_PROCARGS2`), `None` when it is unreadable (another
/// user's process, a zombie, or one that exited).
pub(super) fn command_line(pid: u32) -> Option<String> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    super::procargs(pid)
        .map(|(_, argv)| argv.join(" "))
        .filter(|command| !command.is_empty())
}

/// The device number of the pane's terminal, in the encoding `e_tdev` uses.
pub(super) fn pane_tty(path: &std::path::Path) -> Option<u64> {
    // st_rdev is a signed 32-bit dev_t that std sign-extends; narrow it back first.
    std::fs::metadata(path)
        .ok()
        .map(|meta| u64::from(meta.rdev() as u32))
}
