pub mod process_cwd;
pub mod process_exit;

pub use process_cwd::process_cwd;

/// Quotes `value` as one POSIX shell word.
pub fn quote_posix(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// What ends a bracketed paste.
pub const PASTE_END: &str = "\u{1b}[201~";

/// `body` as text that may be typed into a terminal: every paste terminator is removed, then
/// every control character except CR, LF and TAB (ESC and the C1 ones included), so it can
/// neither end a paste early nor press a key.
pub fn paste_safe(body: &str) -> String {
    body.replace(PASTE_END, "")
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\r' | '\n' | '\t'))
        .collect()
}

/// Constant-time byte-slice comparison to avoid timing side-channels on Bearer auth.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..max_len {
        let ab = if i < a.len() { a[i] } else { 0 };
        let bb = if i < b.len() { b[i] } else { 0 };
        diff |= ab ^ bb;
    }
    diff == 0
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

/// Strips the Windows verbatim prefix from a path handed to a child or shown as text.
pub fn normalize_process_cwd(path: &std::path::Path) -> std::path::PathBuf {
    let Some(path_str) = path.to_str() else {
        return path.to_path_buf();
    };

    if let Some(rest) = path_str.strip_prefix(r"\\?\") {
        if rest
            .as_bytes()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"UNC\"))
        {
            return std::path::PathBuf::from(format!(r"\\{}", &rest[4..]));
        }

        let bytes = rest.as_bytes();
        if bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return std::path::PathBuf::from(rest);
        }
    }

    path.to_path_buf()
}

/// Compares two filesystem paths for equality after stripping Windows verbatim prefixes (`\\?\`,
/// `\\?\UNC\`), normalizing `/` vs `\` separators, and folding ASCII case on Windows paths.
pub fn paths_equivalent(a: &std::path::Path, b: &std::path::Path) -> bool {
    let na = normalize_process_cwd(a);
    let nb = normalize_process_cwd(b);
    let (Some(sa), Some(sb)) = (na.to_str(), nb.to_str()) else {
        return na == nb;
    };
    let is_windows_path = |s: &str| {
        let bytes = s.as_bytes();
        s.starts_with(r"\\")
            || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    };
    let normalize_text = |s: &str, fold_case: bool| -> String {
        let unified = if fold_case {
            s.replace('\\', "/")
        } else {
            s.to_owned()
        };
        let (prefix, rest) = if fold_case && unified.starts_with("//") {
            ("//", &unified[2..])
        } else if unified.starts_with('/') {
            ("/", &unified[1..])
        } else if fold_case
            && unified.len() >= 2
            && unified.as_bytes()[0].is_ascii_alphabetic()
            && unified.as_bytes()[1] == b':'
        {
            if unified.as_bytes().get(2) == Some(&b'/') {
                (&unified[..3], &unified[3..])
            } else {
                (&unified[..2], &unified[2..])
            }
        } else {
            ("", unified.as_str())
        };
        let mut segments = Vec::new();
        for seg in rest.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            segments.push(seg);
        }
        let mut out = String::from(prefix);
        out.push_str(&segments.join("/"));
        if fold_case {
            out.to_ascii_lowercase()
        } else {
            out
        }
    };
    let fold = cfg!(windows) || is_windows_path(sa) || is_windows_path(sb);
    normalize_text(sa, fold) == normalize_text(sb, fold)
}

/// `-EncodedCommand` takes base64 of the script's UTF-16LE bytes.
pub fn powershell_encoded_command(script: &str) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    STANDARD.encode(bytes)
}

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// The child gets no console at all (it does not inherit the launcher's).
pub const DETACHED_PROCESS: u32 = 0x0000_0008;
/// The child leads its own process group, so a Ctrl+C/Ctrl+Break aimed at the launcher's group
/// never reaches it.
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// The child leaves the launcher's job object, so closing that job (a Task Scheduler task ending,
/// a terminal tearing down its job) cannot take the daemon with it.
pub const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// `JOB_OBJECT_LIMIT_BREAKAWAY_OK` | `JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK`.
const JOB_LIMITS_ALLOWING_BREAKAWAY: u32 = 0x0000_0800 | 0x0000_1000;

/// The creation flags a detached child gets. `CREATE_BREAKAWAY_FROM_JOB` makes `CreateProcess` fail
/// with access denied when the launcher sits in a job that forbids breakaway, so it is only asked for
/// when the launcher is in no job, or in one whose limits allow it (`job_limits` is `None` outside a
/// job and when the limits cannot be read is treated as forbidding it).
pub const fn detach_flags_for(in_job: bool, job_limits: Option<u32>) -> u32 {
    let breakaway = match (in_job, job_limits) {
        (false, _) => true,
        (true, Some(limits)) => limits & JOB_LIMITS_ALLOWING_BREAKAWAY != 0,
        (true, None) => false,
    };
    if breakaway {
        CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    } else {
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    }
}

/// [`detach_flags_for`] for this process.
#[cfg(windows)]
pub fn windows_detach_flags() -> u32 {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn IsProcessInJob(process: *mut c_void, job: *mut c_void, result: *mut i32) -> i32;
        fn QueryInformationJobObject(
            job: *mut c_void,
            class: i32,
            info: *mut c_void,
            length: u32,
            returned: *mut u32,
        ) -> i32;
    }
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    // JOBOBJECT_EXTENDED_LIMIT_INFORMATION is 144 bytes on 64-bit Windows; `LimitFlags` is the
    // u32 at byte 16, after the two LARGE_INTEGER time limits.
    let mut info = [0u64; 18];
    let mut in_job = 0i32;
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing; IsProcessInJob reads
    // that handle and a null job (any job) and writes one i32 to a valid out pointer.
    let queried = unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) };
    if queried == 0 {
        return detach_flags_for(true, None);
    }
    if in_job == 0 {
        return detach_flags_for(false, None);
    }
    // SAFETY: a null job handle queries the job of the calling process; `info` is a writable,
    // 8-byte-aligned buffer of exactly the length passed, and the returned-length pointer may be null.
    let read = unsafe {
        QueryInformationJobObject(
            std::ptr::null_mut(),
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            info.as_mut_ptr().cast(),
            std::mem::size_of_val(&info) as u32,
            std::ptr::null_mut(),
        )
    };
    let limits = (read != 0).then(|| info[2] as u32);
    detach_flags_for(true, limits)
}

/// Whether a child spawned with `flags` would stay in the launcher's job object, and so die when
/// that job closes (a GUI quit inside a job that forbids breakaway).
pub const fn detach_keeps_child_in_job(flags: u32) -> bool {
    flags & CREATE_BREAKAWAY_FROM_JOB == 0
}

#[inline]
pub fn configure_no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[inline]
pub fn configure_tokio_no_window(
    cmd: &mut tokio::process::Command,
) -> &mut tokio::process::Command {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn no_window_command<S: AsRef<std::ffi::OsStr>>(program: S) -> std::process::Command {
    let mut c = std::process::Command::new(program);
    configure_no_window(&mut c);
    c
}

pub fn no_window_tokio_command<S: AsRef<std::ffi::OsStr>>(program: S) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(program);
    configure_tokio_no_window(&mut c);
    c
}

/// Makes a spawned child outlive the process that launched it.
///
/// `setsid` in the child puts it in its own session and process group, so a signal aimed at the
/// launcher's group - a force quit, a logout, a session teardown - cannot reach it, and it has no
/// controlling terminal to hang up on. Without this the background daemon is just another member of
/// the GUI's group, which is how 54 of 74 terminal panes were lost on 2026-10-07.
#[cfg(unix)]
pub fn detach_launched_child(command: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt as _;
    // SAFETY:
    // Category: Foreign Function Interface (FFI).
    // Invariant: `pre_exec` runs between fork and exec, where only async-signal-safe calls are
    // legal; `setsid` and `signal` both qualify - they take no pointers, allocate nothing, and
    // return a value instead of unwinding. A failure is returned as an `io::Error`, which the spawn
    // reports to its caller.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            Ok(())
        });
    }
    command
}

/// Windows: no console, its own process group, and out of the launcher's job object whenever that
/// job allows it ([`detach_flags_for`]), so the end of a Task Scheduler task or a terminal's job
/// cannot take the daemon with it.
///
/// It also stops this process's own standard handles from being inherited. `CreateProcess` hands
/// every inheritable handle to the child, whatever its stdio is set to, and the launcher's std
/// handles are inheritable pipes when an sshd or a terminal started it: a daemon holding a copy
/// of the SSH channel's stdout keeps that `ssh` call open until the daemon dies. std duplicates
/// these handles itself for any later child that asks for `Stdio::inherit`, so clearing the flag
/// on the originals changes nothing else.
#[cfg(windows)]
pub fn detach_launched_child(command: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt as _;
    stop_inheriting_std_handles();
    command.creation_flags(windows_detach_flags())
}

#[cfg(windows)]
fn stop_inheriting_std_handles() {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    const STD_HANDLES: [u32; 3] = [-10i32 as u32, -11i32 as u32, -12i32 as u32];
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for which in STD_HANDLES {
        // SAFETY: GetStdHandle only reads the process parameters; a null or INVALID_HANDLE_VALUE
        // result (no such handle) is skipped, and SetHandleInformation only clears one flag on a
        // handle this process owns.
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() && handle as isize != -1 {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Spawns `executable` with `args` detached on Windows (`windows_detach_flags()`), removing any
/// environment variables in `env_remove`, redirecting stdin to `NUL` and stdout/stderr to `log`
/// (or `NUL` when `None`), and pinning handle inheritance via `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
/// to only those stdio handles.
///
/// Clearing `HANDLE_FLAG_INHERIT` on `GetStdHandle(-10/-11/-12)` alone is not enough under
/// OpenSSH + PowerShell: parent shells leave additional inheritable pipe handles open in the
/// process handle table, and `std::process::Command::spawn` calls `CreateProcessW` with
/// `bInheritHandles = TRUE` and no handle list, so the detached child inherits them and keeps the
/// SSH channel open until it exits. Passing an explicit handle list guarantees zero foreign
/// handles cross into the child.
#[cfg(windows)]
pub fn spawn_detached_windows(
    executable: &std::path::Path,
    args: &[&str],
    env_remove: &[&str],
    log: Option<&std::fs::File>,
) -> std::io::Result<u32> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};

    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
    const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
    const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count_chars: u32,
        y_count_chars: u32,
        fill_attribute: u32,
        flags: u32,
        show_window: u16,
        reserved2: u16,
        reserved2_ptr: *mut u8,
        std_input: *mut c_void,
        std_output: *mut c_void,
        std_error: *mut c_void,
    }

    #[repr(C)]
    struct StartupInfoExW {
        startup_info: StartupInfoW,
        attribute_list: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        process: *mut c_void,
        thread: *mut c_void,
        process_id: u32,
        thread_id: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn DuplicateHandle(
            source_process: *mut c_void,
            source: *mut c_void,
            target_process: *mut c_void,
            target: *mut *mut c_void,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            count: u32,
            flags: u32,
            size: *mut usize,
        ) -> i32;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *const c_void,
            size: usize,
            previous: *mut c_void,
            return_size: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        #[allow(clippy::too_many_arguments)]
        fn CreateProcessW(
            application: *const u16,
            command_line: *mut u16,
            process_attributes: *const c_void,
            thread_attributes: *const c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *const c_void,
            current_directory: *const u16,
            startup_info: *const StartupInfoW,
            process_information: *mut ProcessInformation,
        ) -> i32;
    }

    struct HandleListAttr {
        buffer: Box<[u64]>,
    }

    impl HandleListAttr {
        fn new(handles: &[*mut c_void]) -> std::io::Result<Self> {
            let mut size = 0usize;
            // SAFETY: null list queries the required byte size into `size`.
            unsafe {
                InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
            }
            if size == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut buffer =
                vec![0u64; size.div_ceil(std::mem::size_of::<u64>()).max(1)].into_boxed_slice();
            // SAFETY: `buffer` is 8-byte aligned and at least `size` bytes.
            let ok = unsafe {
                InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), 1, 0, &mut size)
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let attr = Self { buffer };
            // SAFETY: `attr.buffer` is initialized; `handles` outlives `attr` in the caller.
            let updated = unsafe {
                UpdateProcThreadAttribute(
                    attr.buffer.as_ptr() as *mut c_void,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                    handles.as_ptr().cast(),
                    std::mem::size_of_val(handles),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if updated == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(attr)
        }

        fn as_mut_ptr(&mut self) -> *mut c_void {
            self.buffer.as_mut_ptr().cast()
        }
    }

    impl Drop for HandleListAttr {
        fn drop(&mut self) {
            // SAFETY: `self.buffer` was initialized by `InitializeProcThreadAttributeList`.
            unsafe {
                DeleteProcThreadAttributeList(self.buffer.as_mut_ptr().cast());
            }
        }
    }

    fn duplicate_inheritable(source: RawHandle) -> std::io::Result<OwnedHandle> {
        let mut duplicate: *mut c_void = std::ptr::null_mut();
        // SAFETY: `source` is a live handle owned by this process; `GetCurrentProcess` returns a
        // pseudo-handle requiring no close.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                source.cast(),
                GetCurrentProcess(),
                &mut duplicate,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `DuplicateHandle` succeeded and returned a freshly owned kernel handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(duplicate.cast()) })
    }

    fn append_windows_arg(buf: &mut Vec<u16>, arg: &std::ffi::OsStr) -> std::io::Result<()> {
        if arg.encode_wide().any(|u| u == 0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "NUL in detached child argument",
            ));
        }
        let wide: Vec<u16> = arg.encode_wide().collect();
        let quote = wide.is_empty()
            || wide
                .iter()
                .any(|&u| u == b' ' as u16 || u == b'\t' as u16 || u == b'"' as u16);
        if quote {
            buf.push(b'"' as u16);
        }
        let mut backslashes = 0usize;
        for unit in wide {
            if unit == b'\\' as u16 {
                backslashes += 1;
            } else {
                if unit == b'"' as u16 {
                    buf.extend(std::iter::repeat_n(b'\\' as u16, backslashes + 1));
                }
                backslashes = 0;
            }
            buf.push(unit);
        }
        if quote {
            buf.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
            buf.push(b'"' as u16);
        }
        Ok(())
    }

    let program = executable.as_os_str();
    if program.is_empty() || program.encode_wide().any(|u| u == 0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid detached child executable path",
        ));
    }
    let mut command_line = vec![b'"' as u16];
    command_line.extend(program.encode_wide());
    command_line.push(b'"' as u16);
    for arg in args {
        command_line.push(b' ' as u16);
        append_windows_arg(&mut command_line, std::ffi::OsStr::new(arg))?;
    }
    command_line.push(0);

    let has_separator = program
        .encode_wide()
        .any(|u| u == b'\\' as u16 || u == b'/' as u16);
    let application_wide: Option<Vec<u16>> = has_separator.then(|| {
        program
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    });

    let env_block: Option<Vec<u16>> = if env_remove.is_empty() {
        None
    } else {
        let mut entries: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
            .filter(|(k, _)| {
                let name = k.to_string_lossy();
                !env_remove.iter().any(|rm| name.eq_ignore_ascii_case(rm))
            })
            .collect();
        entries.sort_by(|(a, _), (b, _)| {
            let a_up: Vec<u16> = a.to_string_lossy().to_uppercase().encode_utf16().collect();
            let b_up: Vec<u16> = b.to_string_lossy().to_uppercase().encode_utf16().collect();
            a_up.cmp(&b_up)
        });
        let mut block = Vec::new();
        for (k, v) in entries {
            if k.is_empty() || k.encode_wide().any(|u| u == 0) || v.encode_wide().any(|u| u == 0) {
                continue;
            }
            block.extend(k.encode_wide());
            block.push(b'=' as u16);
            block.extend(v.encode_wide());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        Some(block)
    };

    let nul_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(r"\\.\NUL")?;
    let nul_inh = duplicate_inheritable(nul_file.as_raw_handle())?;
    let log_inh = match log {
        Some(file) => Some(duplicate_inheritable(file.as_raw_handle())?),
        None => None,
    };
    let std_input = nul_inh.as_raw_handle().cast::<c_void>();
    let std_output = log_inh
        .as_ref()
        .unwrap_or(&nul_inh)
        .as_raw_handle()
        .cast::<c_void>();
    let std_error = std_output;
    // PROC_THREAD_ATTRIBUTE_HANDLE_LIST rejects duplicate handle entries.
    let handles: Box<[*mut c_void]> = if std_output == std_input {
        Box::new([std_input])
    } else {
        Box::new([std_input, std_output])
    };
    let mut attr = HandleListAttr::new(&handles)?;

    let startup = StartupInfoExW {
        startup_info: StartupInfoW {
            cb: std::mem::size_of::<StartupInfoExW>() as u32,
            reserved: std::ptr::null_mut(),
            desktop: std::ptr::null_mut(),
            title: std::ptr::null_mut(),
            x: 0,
            y: 0,
            x_size: 0,
            y_size: 0,
            x_count_chars: 0,
            y_count_chars: 0,
            fill_attribute: 0,
            flags: STARTF_USESTDHANDLES,
            show_window: 0,
            reserved2: 0,
            reserved2_ptr: std::ptr::null_mut(),
            std_input,
            std_output,
            std_error,
        },
        attribute_list: attr.as_mut_ptr(),
    };
    let mut pi = ProcessInformation {
        process: std::ptr::null_mut(),
        thread: std::ptr::null_mut(),
        process_id: 0,
        thread_id: 0,
    };

    let mut flags = windows_detach_flags() | EXTENDED_STARTUPINFO_PRESENT;
    let env_ptr = match &env_block {
        Some(block) => {
            flags |= CREATE_UNICODE_ENVIRONMENT;
            block.as_ptr().cast::<c_void>()
        }
        None => std::ptr::null(),
    };
    let app_ptr = application_wide
        .as_ref()
        .map_or(std::ptr::null(), |wide| wide.as_ptr());

    // SAFETY: all pointers (`app_ptr`, `command_line`, `env_ptr`, `startup`, `attr`, `handles`,
    // `pi`) stay valid and unmoved across `CreateProcessW`; `handles` outlives `attr`.
    let created = unsafe {
        CreateProcessW(
            app_ptr,
            command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            flags,
            env_ptr,
            std::ptr::null(),
            &startup.startup_info,
            &mut pi,
        )
    };
    if created == 0 {
        return Err(std::io::Error::last_os_error());
    }
    drop(attr);
    drop(log_inh);
    drop(nul_inh);
    // SAFETY: `CreateProcessW` succeeded, so both handles are valid and owned here.
    unsafe {
        if !pi.thread.is_null() {
            CloseHandle(pi.thread);
        }
        if !pi.process.is_null() {
            CloseHandle(pi.process);
        }
    }
    Ok(pi.process_id)
}

#[cfg(not(any(unix, windows)))]
pub fn detach_launched_child(command: &mut std::process::Command) -> &mut std::process::Command {
    command
}

/// Returns the running MSIX package family name on Windows (e.g. `ProjectMaho.Ferryx_<hash>`),
/// or `None` for unpackaged / NSIS / dev runs and on every other OS, which has no package identity.
pub fn current_package_family_name() -> Option<String> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentPackageFamilyName(
                packageFamilyNameLength: *mut u32,
                packageFamilyName: *mut u16,
            ) -> i32;
        }
        const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
        let mut len: u32 = 0;
        // SAFETY: a null buffer with a zero length only writes the required length to `len`.
        let rc = unsafe { GetCurrentPackageFamilyName(&mut len, std::ptr::null_mut()) };
        if rc != ERROR_INSUFFICIENT_BUFFER || len == 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        // SAFETY: `buf` holds exactly the `len` UTF-16 units the call above asked for.
        let rc = unsafe { GetCurrentPackageFamilyName(&mut len, buf.as_mut_ptr()) };
        if rc != 0 {
            return None;
        }
        let trimmed_len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let name = String::from_utf16_lossy(&buf[..trimmed_len])
            .trim()
            .to_string();
        (!name.is_empty()).then_some(name)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Start time of a live process in a platform-specific monotonic unit, or None when the
/// process is gone or the value cannot be read. Only equality between two readings matters.
#[cfg(target_os = "macos")]
pub fn process_start_time(pid: u32) -> Option<u64> {
    // SAFETY: proc_bsdinfo is a plain C struct; the all-zero pattern is valid.
    let mut info = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
    let size = std::mem::size_of_val(&info) as i32;
    // SAFETY: `info` is a valid, writable proc_bsdinfo of exactly `size` bytes.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if read != size || info.pbi_pid != pid {
        return None;
    }
    info.pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(info.pbi_start_tvusec)
}

#[cfg(target_os = "linux")]
pub fn process_start_time(pid: u32) -> Option<u64> {
    start_time_in_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// `None` for a process that ended and was not reaped, which can last for ever where pid 1 reaps
/// nothing (a container without an init). Darwin and Windows report none for it either.
#[cfg(target_os = "linux")]
fn start_time_in_stat(stat: &str) -> Option<u64> {
    // The command name may contain spaces and parentheses; fields resume after the last ')'.
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let ended = matches!(fields.next()?, "Z" | "X" | "x");
    // num_threads is field 20, starttime field 22. A process whose first thread ended reads as a
    // zombie too while its other threads still run.
    let threads: u32 = fields.nth(16)?.parse().ok()?;
    if ended && threads <= 1 {
        return None;
    }
    fields.nth(1)?.parse().ok()
}

#[cfg(windows)]
pub fn process_start_time(pid: u32) -> Option<u64> {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetProcessTimes(
            handle: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const STILL_ACTIVE: u32 = 259;

    // SAFETY: OpenProcess takes plain integers and returns a handle or null.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut creation = FileTime::default();
    let mut exit = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    let mut code = 0u32;
    // SAFETY: `handle` was opened above with PROCESS_QUERY_LIMITED_INFORMATION, every out
    // pointer is a valid stack value, and the handle is closed exactly once after its last use.
    let (times_ok, alive) = unsafe {
        let times_ok =
            GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0;
        let alive = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE;
        CloseHandle(handle);
        (times_ok, alive)
    };
    (times_ok && alive).then(|| (u64::from(creation.high) << 32) | u64::from(creation.low))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

fn invalid_drop_arg(msg: impl Into<String>) -> crate::ipc_error::IpcError {
    crate::ipc_error::IpcError::new(crate::ipc_error::IpcErrorCode::InvalidArgument, msg)
}

pub fn validate_drop_file_name(file_name: &str) -> Result<(), crate::ipc_error::IpcError> {
    if file_name.is_empty() || file_name.len() > 255 {
        return Err(invalid_drop_arg("Invalid drop file name length"));
    }
    if file_name == "." || file_name == ".." {
        return Err(invalid_drop_arg(
            "Drop file name cannot be a relative directory reference",
        ));
    }
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
        return Err(invalid_drop_arg("Path traversal is forbidden"));
    }
    if file_name.chars().any(|c| c.is_control()) {
        return Err(invalid_drop_arg(
            "Control characters forbidden in drop file name",
        ));
    }
    if file_name
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err(invalid_drop_arg("Invalid characters in drop file name"));
    }
    if file_name.ends_with(' ') || file_name.ends_with('.') {
        return Err(invalid_drop_arg(
            "Drop file name cannot end with space or dot",
        ));
    }
    Ok(())
}

/// Sanitizes an arbitrary local file name so it is guaranteed to pass [`validate_drop_file_name`].
pub fn sanitize_drop_file_name(raw: &str) -> String {
    let base = std::path::Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(raw);
    let mut sanitized = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            sanitized.push('_');
        } else {
            sanitized.push(ch);
        }
    }
    let trimmed = sanitized.trim_matches([' ', '.'].as_slice());
    let mut candidate = if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed.to_string()
    };

    let stem = candidate.split('.').next().unwrap_or(&candidate);
    let is_reserved = matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_reserved {
        candidate = format!("_{candidate}");
    }

    if candidate.len() > 200 {
        let extension = std::path::Path::new(&candidate)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let stem_budget = 200usize.saturating_sub(extension.len());
        let mut truncated = String::new();
        for ch in candidate.chars() {
            if truncated.len() + ch.len_utf8() > stem_budget {
                break;
            }
            truncated.push(ch);
        }
        let clean_stem = truncated.trim_end_matches([' ', '.'].as_slice());
        candidate = format!("{clean_stem}{extension}");
        if candidate.is_empty() {
            candidate = "file".to_string();
        }
    }
    candidate
}

/// Fallback for legacy hosts whose `validate_paste_file_name` requires ASCII `[a-zA-Z0-9._-]`
/// and a dot with non-empty extension.
pub fn legacy_safe_drop_file_name(upload_id: &str, file_name: &str) -> String {
    let sanitized = sanitize_drop_file_name(file_name);
    let mut ascii = String::with_capacity(sanitized.len());
    for ch in sanitized.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_' {
            ascii.push(ch);
        } else {
            ascii.push('_');
        }
    }
    let prefix = if upload_id.len() >= 8 {
        &upload_id[..8]
    } else {
        "paste"
    };
    let mut parts: Vec<&str> = ascii.split('.').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return format!("{prefix}.dat");
    }
    let ext = if parts.len() > 1 {
        parts.pop().unwrap()
    } else {
        "dat"
    };
    let stem = parts.join("_");
    let stem = stem.trim_matches(['_', '-'].as_slice());
    let stem = if stem.is_empty() { "file" } else { stem };
    let max_stem_len = 120usize.saturating_sub(prefix.len() + 1 + 1 + ext.len());
    let truncated_stem = if stem.len() > max_stem_len {
        &stem[..max_stem_len]
    } else {
        stem
    };
    format!("{prefix}_{truncated_stem}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn an_ended_process_nobody_reaped_has_no_start_time() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "read _"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert!(process_start_time(child.id()).is_some());
        drop(child.stdin.take());
        // SAFETY: a zeroed siginfo_t is valid; WNOWAIT leaves the child unreaped.
        let waited = unsafe {
            let mut info = std::mem::zeroed::<libc::siginfo_t>();
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0);
        assert_eq!(process_start_time(child.id()), None);
        child.wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_whose_first_thread_ended_still_has_its_start_time() {
        let stat = |state: &str, threads: u32| {
            start_time_in_stat(&format!(
                "7 (a) b) {state} 1 7 7 0 -1 0 0 0 0 0 0 0 0 0 20 0 {threads} 0 4242 0 0"
            ))
        };
        assert_eq!(stat("S", 1), Some(4242));
        assert_eq!(stat("Z", 2), Some(4242));
        assert_eq!(stat("Z", 1), None);
    }

    #[cfg(windows)]
    #[test]
    fn test_no_window_command_spawn_succeeds() {
        // std exposes no getter for creation flags, so the assertion here is
        // behavioral: the helper-configured command must spawn and report
        // success. The flag application itself is a single cfg(windows) call
        // site in configure_no_window, verified by review.
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
        let status = no_window_command("cmd")
            .args(["/C", "exit", "0"])
            .status()
            .expect("cmd spawn with CREATE_NO_WINDOW must succeed");
        assert!(status.success());
    }

    #[cfg(not(windows))]
    #[test]
    fn test_configure_no_window_passthrough() {
        let mut cmd = std::process::Command::new("echo");
        let returned = configure_no_window(&mut cmd);
        assert_eq!(returned.get_program(), "echo");

        let mut tokio_cmd = tokio::process::Command::new("echo");
        let returned_tokio = configure_tokio_no_window(&mut tokio_cmd);
        assert_eq!(returned_tokio.as_std().get_program(), "echo");
    }

    /// A detached daemon must leave the launcher's job when it can, and must still start (inside the
    /// job) when the job forbids breakaway, because asking for it there fails the whole spawn.
    #[test]
    fn detach_flags_break_away_only_where_the_job_allows_it() {
        let detached = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        let both = CREATE_BREAKAWAY_FROM_JOB | detached;
        assert_eq!(detach_flags_for(false, None), both);
        assert_eq!(detach_flags_for(true, Some(0x0800)), both, "BREAKAWAY_OK");
        assert_eq!(
            detach_flags_for(true, Some(0x1000)),
            both,
            "SILENT_BREAKAWAY_OK"
        );
        assert_eq!(
            detach_flags_for(true, Some(0x2000)),
            detached,
            "KILL_ON_JOB_CLOSE only"
        );
        assert_eq!(detach_flags_for(true, None), detached, "unreadable limits");
        assert_eq!(detach_flags_for(false, None) & CREATE_NO_WINDOW, 0);
        assert!(!detach_keeps_child_in_job(detach_flags_for(false, None)));
        assert!(!detach_keeps_child_in_job(detach_flags_for(
            true,
            Some(0x0800)
        )));
        assert!(detach_keeps_child_in_job(detach_flags_for(
            true,
            Some(0x2000)
        )));
        assert!(detach_keeps_child_in_job(detach_flags_for(true, None)));
    }

    /// An sshd starts the CLI with inheritable pipe handles as its stdio. A daemon it detaches must
    /// not hold copies of them, or the `ssh` call that ran `service install` stays open until the
    /// daemon dies (s8, 2026-12-17). The fixture child below detaches a long-lived grandchild with
    /// null stdio and exits; its stdout pipe must reach EOF while that grandchild still runs.
    #[cfg(windows)]
    #[test]
    fn a_detached_child_holds_no_copy_of_the_launchers_stdio() {
        use std::io::Read as _;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "util::tests::detached_stdio_fixture",
                "--nocapture",
            ])
            .env("FERRYX_DETACHED_STDIO_FIXTURE", "1")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = output.stdout.unwrap();
        let (sender, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            let _ = sender.send(text);
        });
        let text = received.recv_timeout(std::time::Duration::from_secs(45));
        // Whatever happened, end the grandchild this test started.
        let pid = text.as_deref().ok().and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("DETACHED_PID "))
                .map(|pid| pid.trim().to_string())
        });
        if let Some(pid) = &pid {
            let _ = no_window_command("taskkill")
                .args(["/PID", pid, "/F"])
                .output();
        }
        let text =
            text.expect("the launcher's stdout stayed open: the detached child inherited it");
        assert!(pid.is_some(), "fixture output: {text}");
    }

    #[cfg(windows)]
    #[test]
    fn detached_stdio_fixture() {
        if std::env::var_os("FERRYX_DETACHED_STDIO_FIXTURE").is_none() {
            return;
        }
        let mut command = std::process::Command::new("ping");
        command
            .args(["-n", "120", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        detach_launched_child(&mut command);
        let child = command.spawn().expect("spawn detached grandchild");
        println!("DETACHED_PID {}", child.id());
    }

    #[cfg(windows)]
    #[test]
    fn spawn_detached_windows_preserves_file_not_found() {
        let dir = tempfile::tempdir().expect("isolated executable directory");
        let error = spawn_detached_windows(&dir.path().join("missing.exe"), &[], &[], None)
            .expect_err("a missing executable cannot be spawned");
        assert_eq!(error.raw_os_error(), Some(2));
    }

    #[cfg(windows)]
    #[test]
    fn spawn_detached_windows_leaks_neither_stdio_nor_extra_inheritable_handles() {
        use std::ffi::c_void;
        use std::io::Read as _;
        use std::os::windows::io::{FromRawHandle as _, OwnedHandle};

        struct KillOnDrop(Option<String>);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                if let Some(pid) = &self.0 {
                    let _ = no_window_command("taskkill")
                        .args(["/PID", pid, "/F"])
                        .output();
                }
            }
        }

        #[repr(C)]
        struct SecurityAttributes {
            length: u32,
            security_descriptor: *mut c_void,
            inherit_handle: i32,
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn CreatePipe(
                read: *mut *mut c_void,
                write: *mut *mut c_void,
                attributes: *const c_void,
                size: u32,
            ) -> i32;
            fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
        }

        let sa = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            security_descriptor: std::ptr::null_mut(),
            inherit_handle: 1,
        };
        let (mut extra_read, mut extra_write) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: `CreatePipe` fills both handles with valid OS pipe ends.
        assert_ne!(
            unsafe {
                CreatePipe(
                    &mut extra_read,
                    &mut extra_write,
                    (&sa as *const SecurityAttributes).cast(),
                    0,
                )
            },
            0
        );
        // SAFETY: `extra_read` is a valid pipe handle owned here; clears HANDLE_FLAG_INHERIT.
        unsafe {
            SetHandleInformation(extra_read, 1, 0);
        }
        // SAFETY: both handles came from `CreatePipe` and are owned exclusively here.
        let mut extra_reader =
            std::fs::File::from(unsafe { OwnedHandle::from_raw_handle(extra_read.cast()) });
        // SAFETY: `extra_write` came from `CreatePipe` and is owned exclusively here.
        let extra_writer = unsafe { OwnedHandle::from_raw_handle(extra_write.cast()) };

        let temp = tempfile::tempdir().unwrap();
        let log_path = temp.path().join("detached.log");

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "util::tests::spawn_detached_windows_fixture",
                "--nocapture",
            ])
            .env("FERRYX_SPAWN_DETACHED_WIN_FIXTURE", "1")
            .env("FERRYX_SPAWN_DETACHED_WIN_LOG", &log_path)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        drop(extra_writer);

        let mut stdout = output.stdout.unwrap();
        let (tx_out, rx_out) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            let _ = tx_out.send(text);
        });
        let (tx_extra, rx_extra) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = extra_reader.read_to_end(&mut buf);
            let _ = tx_extra.send(());
        });

        let text = rx_out.recv_timeout(std::time::Duration::from_secs(15));
        let extra_eof = rx_extra.recv_timeout(std::time::Duration::from_secs(15));
        let pid = text.as_deref().ok().and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("DETACHED_WIN_PID "))
                .map(|pid| pid.trim().to_string())
        });
        let _cleanup = KillOnDrop(pid.clone());
        let text = text.expect("launcher stdout stayed open: detached child inherited stdout");
        extra_eof.expect(
            "extra inheritable pipe stayed open: detached child inherited a foreign handle",
        );
        assert!(pid.is_some(), "fixture output: {text}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut log_text = String::new();
        while std::time::Instant::now() < deadline {
            if let Ok(content) = std::fs::read_to_string(&log_path) {
                if !content.is_empty() {
                    log_text = content;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(
            log_text.contains("DETACHED_LOG_OK removed=true"),
            "detached grandchild should flush log and drop env_remove var in {}: got {log_text:?}",
            log_path.display()
        );
    }

    #[cfg(windows)]
    #[test]
    fn spawn_detached_windows_fixture() {
        if std::env::var_os("FERRYX_SPAWN_DETACHED_WIN_GRANDCHILD").is_some() {
            use std::io::Write as _;
            let removed = std::env::var_os("FERRYX_SPAWN_DETACHED_WIN_FIXTURE").is_none();
            let _ = writeln!(std::io::stdout(), "DETACHED_LOG_OK removed={removed}");
            let _ = std::io::stdout().flush();
            std::thread::sleep(std::time::Duration::from_secs(60));
            return;
        }
        if std::env::var_os("FERRYX_SPAWN_DETACHED_WIN_FIXTURE").is_none() {
            return;
        }
        let log_path = std::env::var_os("FERRYX_SPAWN_DETACHED_WIN_LOG").unwrap();
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .expect("open detached fixture log");
        std::env::set_var("FERRYX_SPAWN_DETACHED_WIN_GRANDCHILD", "1");
        let exe = std::env::current_exe().expect("current_exe");
        let pid = spawn_detached_windows(
            &exe,
            &[
                "--exact",
                "util::tests::spawn_detached_windows_fixture",
                "--nocapture",
            ],
            &["FERRYX_SPAWN_DETACHED_WIN_FIXTURE"],
            Some(&log),
        )
        .expect("spawn_detached_windows");
        println!("DETACHED_WIN_PID {pid}");
    }

    /// The daemon must not be a member of the launcher's session or process group: that membership
    /// is what let a GUI teardown take every PTY with it on 2026-10-07.
    #[cfg(unix)]
    #[test]
    fn a_detached_child_leads_its_own_session() {
        use std::io::BufRead as _;

        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "echo ready; exec sleep 30"])
            .stdout(std::process::Stdio::piped());
        detach_launched_child(&mut command);
        let mut child = command.spawn().expect("spawn detached child");

        // Reading "ready" proves the child already reached `exec`, which happens only after the
        // `pre_exec` detach ran, so the session/group ids below are the settled ones rather than a
        // pre-detach snapshot.
        let stdout = child.stdout.take().expect("child stdout");
        let mut line = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read child readiness line");
        assert_eq!(line.trim(), "ready");

        let pid = child.id() as libc::pid_t;
        // SAFETY:
        // Category: Foreign Function Interface (FFI).
        // Invariant: `getsid`/`getpgid` take a pid (0 meaning "this process") and return a value;
        // they dereference no pointers and have no side effects.
        let (child_session, child_group, own_session) =
            unsafe { (libc::getsid(pid), libc::getpgid(pid), libc::getsid(0)) };
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(child_session, pid, "the child must lead its own session");
        assert_eq!(
            child_group, pid,
            "the child must lead its own process group"
        );
        assert_ne!(
            child_session, own_session,
            "the child must not share our session"
        );
    }

    #[test]
    fn constant_time_eq_checks_value_and_length() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"secret1"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn constant_time_eq_rejects_length_diff_multiple_of_256() {
        let short = vec![0u8; 4];
        let long = vec![0u8; 4 + 256];
        assert!(!constant_time_eq(&short, &long));
        assert!(!constant_time_eq(&long, &short));
    }

    #[test]
    fn normalize_process_cwd_strips_windows_verbatim_paths() {
        use std::path::{Path, PathBuf};

        assert_eq!(
            normalize_process_cwd(Path::new(r"\\?\C:\Windows\System32")),
            PathBuf::from(r"C:\Windows\System32")
        );
        assert_eq!(
            normalize_process_cwd(Path::new(r"\\?\c:\Users\test\project")),
            PathBuf::from(r"c:\Users\test\project")
        );
        assert_eq!(
            normalize_process_cwd(Path::new(r"\\?\D:")),
            PathBuf::from(r"D:")
        );
        assert_eq!(
            normalize_process_cwd(Path::new(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            normalize_process_cwd(Path::new(r"\\?\unc\server\share")),
            PathBuf::from(r"\\server\share")
        );
        assert_eq!(
            normalize_process_cwd(Path::new(r"\\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            normalize_process_cwd(Path::new(r"C:\Windows\System32")),
            PathBuf::from(r"C:\Windows\System32")
        );
        assert_eq!(
            normalize_process_cwd(Path::new("/Users/test/project")),
            PathBuf::from("/Users/test/project")
        );
        assert_eq!(
            normalize_process_cwd(Path::new("relative/path")),
            PathBuf::from("relative/path")
        );
        assert_eq!(
            normalize_process_cwd(Path::new(
                r"\\?\Volume{b75e2c83-0000-0000-0000-602200000000}\"
            )),
            PathBuf::from(r"\\?\Volume{b75e2c83-0000-0000-0000-602200000000}\")
        );
    }

    #[test]
    fn powershell_encoded_command_round_trips_utf16le() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        for script in ["echo hi", "Write-Output '한글 🚀'"] {
            let encoded = powershell_encoded_command(script);
            let bytes = STANDARD.decode(&encoded).expect("valid base64");
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            assert_eq!(String::from_utf16(&units).expect("valid utf16"), script);
        }
    }

    #[test]
    fn paths_equivalent_normalizes_verbatim_separators_and_windows_case() {
        use std::path::Path;
        assert!(paths_equivalent(
            Path::new(r"\\?\C:\Users\Dev\Repo"),
            Path::new(r"c:/users/dev/repo/")
        ));
        assert!(paths_equivalent(
            Path::new(r"\\?\UNC\SERVER\Share\Repo"),
            Path::new(r"\\server\share\repo")
        ));
        assert!(!paths_equivalent(
            Path::new(r"C:\Users\Dev\Repo"),
            Path::new(r"C:\Users\Dev\Repo-Other")
        ));
        assert!(paths_equivalent(
            Path::new("/home/dev/repo"),
            Path::new("/home/dev/repo/")
        ));
        assert!(paths_equivalent(
            Path::new("/home//dev/./repo"),
            Path::new("/home/dev/repo")
        ));
        #[cfg(not(windows))]
        assert!(!paths_equivalent(
            Path::new(r"/home/dev/a\b"),
            Path::new("/home/dev/a/b")
        ));
        assert_eq!(
            normalize_process_cwd(Path::new(r"\\?\ab한")),
            std::path::PathBuf::from(r"\\?\ab한")
        );
    }
}
