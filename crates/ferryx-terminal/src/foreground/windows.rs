//! The Windows process listing the foreground observer classifies ConPTY panes against: one
//! `NtQuerySystemInformation(SystemProcessInformation)` instead of a `powershell.exe` +
//! `Get-CimInstance` launch. The table carries every process's parent, image name, logon
//! session and creation time without opening any of them, so a process this user may not open
//! still has a known creation time, as it had in `Win32_Process`.
use super::Process;
use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation,
};
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, STATUS_INFO_LENGTH_MISMATCH,
    UNICODE_STRING,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;

/// Offset of `CreateTime` inside `SYSTEM_PROCESS_INFORMATION::Reserved1`: the struct's
/// documented reserved block covers WorkingSetPrivateSize, HardFaultCount,
/// NumberOfThreadsHighWatermark, CycleTime, then CreateTime (struct offset 32 on every target).
const CREATE_TIME: usize = 24;

/// Every process with its parent, image name, logon session and creation time. The command line
/// is read later, only for the rows a classification inspects.
pub(super) fn sample() -> std::io::Result<Vec<Process>> {
    // u64 cells keep every entry 8-byte aligned.
    let mut buffer = vec![0u64; 64 * 1024];
    loop {
        let bytes = u32::try_from(buffer.len() * 8).map_err(std::io::Error::other)?;
        let mut needed = 0u32;
        // SAFETY: `buffer` holds `bytes` bytes; the call writes at most that many.
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                buffer.as_mut_ptr().cast(),
                bytes,
                &mut needed,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            // Room for processes started before the next call.
            let wanted = (needed as usize).max(buffer.len() * 8) + 64 * 1024;
            buffer.resize(wanted.div_ceil(8), 0);
            continue;
        }
        if status < 0 {
            return Err(std::io::Error::other(format!(
                "NtQuerySystemInformation(SystemProcessInformation) failed: {status:#010x}"
            )));
        }
        break;
    }
    let total = buffer.len() * 8;
    let base = buffer.as_ptr().cast::<u8>();
    let mut processes = Vec::new();
    let mut offset = 0usize;
    loop {
        if offset + std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>() > total {
            return Err(std::io::Error::other(
                "process table entry past the end of the buffer",
            ));
        }
        // SAFETY: the entry lies inside `buffer` (checked above); its ImageName points into the
        // same buffer, which outlives this read.
        let entry = unsafe {
            base.add(offset)
                .cast::<SYSTEM_PROCESS_INFORMATION>()
                .read_unaligned()
        };
        let mut created = [0u8; 8];
        created.copy_from_slice(&entry.Reserved1[CREATE_TIME..CREATE_TIME + 8]);
        let created = i64::from_ne_bytes(created);
        processes.push(Process {
            pid: entry.UniqueProcessId as usize as u32,
            // InheritedFromUniqueProcessId.
            parent: entry.Reserved2 as usize as u32,
            name: unicode(&entry.ImageName).unwrap_or_default(),
            command: std::sync::OnceLock::new(),
            session: Some(entry.SessionId),
            // The idle process has no creation time.
            created: (created > 0).then_some(created),
        });
        if entry.NextEntryOffset == 0 {
            break;
        }
        offset += entry.NextEntryOffset as usize;
    }
    Ok(processes)
}

/// The text of a `UNICODE_STRING` whose buffer is still alive.
fn unicode(text: &UNICODE_STRING) -> Option<String> {
    if text.Buffer.is_null() || text.Length == 0 {
        return None;
    }
    // SAFETY: `Length` bytes of UTF-16 start at `Buffer`, which the caller keeps alive.
    let chars = unsafe { std::slice::from_raw_parts(text.Buffer, usize::from(text.Length) / 2) };
    Some(String::from_utf16_lossy(chars))
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle was returned open by OpenProcess.
        unsafe { CloseHandle(self.0) };
    }
}

/// The exit code Windows reports for a process that still runs.
const STILL_ACTIVE: u32 = 259;

/// Whether `pid` is known to run nothing any more: no process has it, or the one that does has
/// ended and only an open handle keeps it. One this user may not query counts as running.
pub(super) fn has_exited(pid: u32) -> bool {
    // SAFETY: a query-only handle; null is failure.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return std::io::Error::last_os_error().raw_os_error()
            == Some(ERROR_INVALID_PARAMETER as i32);
    }
    let process = Handle(process);
    let mut code = STILL_ACTIVE;
    // SAFETY: a valid out-parameter on a handle opened with query rights.
    unsafe { GetExitCodeProcess(process.0, &mut code) != 0 && code != STILL_ACTIVE }
}

/// The process's command line, `None` when it cannot be read (it exited, or this user may not
/// query it) or when the pid now names a process created at another time than `created`, the
/// listing's creation time: the open handle pins the process, so the check cannot race.
pub(super) fn command_line(pid: u32, created: Option<i64>) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: a query-only handle; null is failure.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let process = Handle(process);
    if let Some(created) = created {
        let zero = || FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut creation, mut exit, mut kernel, mut user) = (zero(), zero(), zero(), zero());
        // SAFETY: four FILETIME out-parameters on a handle opened with query rights.
        let read =
            unsafe { GetProcessTimes(process.0, &mut creation, &mut exit, &mut kernel, &mut user) };
        if read == 0 {
            return None;
        }
        let opened = (i64::from(creation.dwHighDateTime) << 32) | i64::from(creation.dwLowDateTime);
        if opened != created {
            return None;
        }
    }
    let mut needed = 0u32;
    // SAFETY: a size probe; a zero-length buffer is never written.
    unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessCommandLineInformation,
            std::ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if (needed as usize) < std::mem::size_of::<UNICODE_STRING>() {
        return None;
    }
    // u64 cells keep the UNICODE_STRING header aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: `buffer` holds at least `needed` bytes.
    let status = unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessCommandLineInformation,
            buffer.as_mut_ptr().cast(),
            u32::try_from(buffer.len() * 8).ok()?,
            &mut needed,
        )
    };
    if status < 0 {
        return None;
    }
    // SAFETY: on success the buffer starts with a UNICODE_STRING whose Buffer points into it.
    unicode(unsafe { &*buffer.as_ptr().cast::<UNICODE_STRING>() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child started from this process is listed under it, in its logon session, with its
    /// image name, creation time and command line, read without launching anything else.
    #[test]
    fn the_listing_shows_a_spawned_child_with_its_parent_and_command_line() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "ping -n 30 127.0.0.1 >NUL"])
            .spawn()
            .unwrap();
        let listed = sample().unwrap();
        let own = listed
            .iter()
            .find(|row| row.pid == std::process::id())
            .expect("this process is listed");
        let row = listed
            .iter()
            .find(|row| row.pid == child.id())
            .expect("the child is listed");
        assert_eq!(row.parent, std::process::id());
        assert!(row.name.eq_ignore_ascii_case("cmd.exe"), "{}", row.name);
        assert_eq!(row.session, own.session);
        assert!(row
            .created
            .is_some_and(|created| created >= own.created.unwrap()));
        let command = command_line(child.id(), row.created).expect("command line");
        assert!(command.contains("ping -n 30 127.0.0.1"), "{command}");
        assert_eq!(
            command_line(child.id(), row.created.map(|created| created - 1)),
            None,
            "a pid created at another time is another process"
        );
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
