pub(crate) mod process_exit;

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

#[cfg(not(any(unix, windows)))]
pub fn detach_launched_child(command: &mut std::process::Command) -> &mut std::process::Command {
    command
}

#[cfg(test)]
mod tests {
    use super::*;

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
            .args(["--exact", "util::tests::detached_stdio_fixture", "--nocapture"])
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
        let text = text.expect("the launcher's stdout stayed open: the detached child inherited it");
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
}
