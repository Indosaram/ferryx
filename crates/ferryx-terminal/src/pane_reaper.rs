//! The pane reaper (Linux): the mark of a pane without vault access on a host where the daemon
//! may not give it a cgroup of its own (a container, WSL without systemd, a daemon started in a
//! root-owned login scope).
//!
//! The pane's child is this binary, started as `<exe> __ferryx-pane-reaper -- <program> <argv0>
//! <args...>` (see [`portable_pty::cmdbuilder::InheritedMark::Reaper`]); a constructor below runs
//! it before `main` in every binary that links this crate, so the daemon's own executable and a
//! test binary alike can stand in for it. Three processes, all in the pane's session:
//!
//! - the **stand-in** is the pane child the daemon waits for: the session leader, in whose
//!   process group the program runs, so the daemon's group signals and the terminal's keys reach
//!   the program as before. It starts the reapers, records them, and exits as the program did.
//!   It ignores the keyboard's SIGINT and SIGQUIT (the program gets them itself); a hangup or
//!   SIGTERM ends it, and its end hangs up the terminal for the program, as a shell's would;
//! - the **outer** and **inner reaper** are child subreapers (`PR_SET_CHILD_SUBREAPER`), not
//!   dumpable, in a process group of their own, so the hangup of the pane's terminal does not
//!   reach them; the inner one starts the program in the pane's process group. A process that leaves the pane (`setsid`, a double
//!   fork) is reparented to the inner reaper, so both reapers stay among its ancestors for as long
//!   as it lives: the vault-off record names them (pid and start time) and the vault gate bars
//!   every process below a recorded reaper, in this daemon and in any that takes over.
//!
//! The reapers hold neither the pane's terminal nor a pipe once the program has started and
//! reported, and each exits when it has no descendant left.
//!
//! Killing a reaper from inside the pane does not free its descendants: if the inner reaper dies
//! by a signal, its orphans are reparented to the outer one, which kills every process below it;
//! if the outer one dies, the inner one is told (`PR_SET_PDEATHSIG`) and kills every process below
//! itself. Only both killed in the same instant leave orphans to init; that is not caught.

use std::ffi::OsString;
use std::path::PathBuf;

/// The hidden subcommand the pane child runs.
pub const SUBCOMMAND: &str = "__ferryx-pane-reaper";

/// The mark of a vault-off pane that runs below a reaper which records itself in `record`, or
/// `None` when this executable cannot be named.
pub(crate) fn mark(record: PathBuf) -> Option<portable_pty::cmdbuilder::InheritedMark> {
    // Keeps the constructor below linked into every binary that can start a reaper pane.
    let _linked: fn() = reaper_entry;
    Some(portable_pty::cmdbuilder::InheritedMark::Reaper {
        program: std::env::current_exe().ok()?,
        args: vec![SUBCOMMAND.into()],
        record,
    })
}

/// The reapers a stand-in recorded in `record`: pid and start time, one per line. Blocking.
pub fn read_record(record: &std::path::Path) -> Vec<(u32, Option<u64>)> {
    std::fs::read_to_string(record)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (pid, start) = line.split_once(' ')?;
            Some((pid.parse().ok()?, start.parse().ok()))
        })
        .collect()
}

/// Runs the stand-in before `main` when this process was started as a pane reaper.
#[ctor::ctor]
fn reaper_entry() {
    let Ok(cmdline) = std::fs::read("/proc/self/cmdline") else {
        return;
    };
    let mut args = cmdline
        .split(|byte| *byte == 0)
        .map(|arg| {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::OsStr::from_bytes(arg).to_os_string()
        })
        .collect::<Vec<_>>();
    if args.get(1).map(OsString::as_os_str) != Some(SUBCOMMAND.as_ref()) {
        return;
    }
    // The last NUL ends the last argument; it does not start another one.
    if args.last().is_some_and(|arg| arg.is_empty()) {
        args.pop();
    }
    let code = match args.iter().position(|arg| arg == "--") {
        Some(start) => run(args.split_off(start + 1)),
        None => 2,
    };
    // SAFETY: ends this process before `main`, which must not run.
    unsafe { libc::_exit(code) }
}

/// The stand-in: `program` (resolved), its `argv[0]` and its arguments. Returns the exit code.
fn run(program: Vec<OsString>) -> i32 {
    if program.len() < 2 {
        return 2;
    }
    let Some(record) = std::env::var_os(portable_pty::cmdbuilder::PANE_REAPER_RECORD_ENV) else {
        return 2;
    };
    let (status_read, status_write) = pipe();
    let (go_read, go_write) = pipe();
    // SAFETY: fork has no preconditions; the child only runs `outer` and exits.
    let outer = unsafe { libc::fork() };
    if outer < 0 {
        return 126;
    }
    if outer == 0 {
        // SAFETY: closing descriptors this process owns.
        unsafe {
            libc::close(status_read);
            libc::close(go_write);
        }
        outer_reaper(status_write, go_read, &program);
    }
    // SAFETY: closing descriptors this process owns.
    unsafe {
        libc::close(status_write);
        libc::close(go_read);
    }
    detach_stdio();
    let mut message = Reader(status_read);
    let Some((b'R', inner)) = message.next() else {
        kill_reapers(outer, None);
        return 126;
    };
    let recorded = [outer, inner]
        .iter()
        .map(|pid| {
            let pid = *pid as u32;
            ferryx_foundation::util::process_start_time(pid).map(|start| format!("{pid} {start}\n"))
        })
        .collect::<Option<String>>();
    // The reapers are recorded before the program runs: it is never unmarked.
    let written = recorded.is_some_and(|text| write_private(&PathBuf::from(&record), &text));
    if !written {
        kill_reapers(outer, Some(inner));
        return 126;
    }
    // SAFETY: writing one byte to, then closing, a pipe this process owns.
    unsafe {
        libc::write(go_write, b"g".as_ptr().cast(), 1);
        libc::close(go_write);
    }
    // SAFETY: setting dispositions, after the fork, so the reapers and the program keep theirs.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let mut status = None;
    let mut program = 0;
    while let Some((tag, value)) = message.next() {
        match tag {
            b'P' => program = value,
            b'S' => {
                status = Some(value);
                break;
            }
            _ => {}
        }
    }
    let Some(status) = status else {
        // The reapers died before the program ended: it runs unrecorded no more.
        if program > 0 {
            // SAFETY: a plain signal to a pid.
            unsafe { libc::kill(program, libc::SIGKILL) };
        }
        return 1;
    };
    if libc::WIFSIGNALED(status) {
        let signal = libc::WTERMSIG(status);
        // SAFETY: resetting a disposition and signalling this process, as the program died.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::kill(libc::getpid(), signal);
        }
        return 128 + signal;
    }
    libc::WEXITSTATUS(status)
}

/// Set in the inner reaper when the outer one died.
static ORPHANED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn install(signal: libc::c_int, handler: libc::sighandler_t) {
    // SAFETY: a zeroed sigaction with a handler and an empty mask; no SA_RESTART, so a blocking
    // wait returns EINTR and the loop looks at the flags.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(signal, &action, std::ptr::null_mut());
    }
}

/// The outer reaper: a subreaper that starts the inner one and, if the inner one is killed, kills
/// the orphans it then adopts.
fn outer_reaper(status_write: libc::c_int, go_read: libc::c_int, program: &[OsString]) -> ! {
    become_reaper();
    // SAFETY: plain process calls.
    let (outer, stand_in) = unsafe { (libc::getpid(), libc::getppid()) };
    // SAFETY: as above; the child runs `inner_reaper` and exits.
    let inner = unsafe { libc::fork() };
    if inner == 0 {
        inner_reaper(outer, stand_in, status_write, go_read, program);
    }
    send(status_write, b'R', inner);
    // SAFETY: closing descriptors this process owns.
    unsafe {
        libc::close(status_write);
        libc::close(go_read);
    }
    detach_stdio();
    reap(|pid, status| {
        if pid == inner && !(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0) {
            kill_descendants(outer);
        }
    });
    // SAFETY: ends this process without running the parent's exit handlers.
    unsafe { libc::_exit(0) }
}

/// The inner reaper: a subreaper that starts the program and reports its pid and its end to the
/// stand-in. If the outer reaper dies first, it kills every process below itself.
fn inner_reaper(
    outer: libc::pid_t,
    stand_in: libc::pid_t,
    status_write: libc::c_int,
    go_read: libc::c_int,
    program: &[OsString],
) -> ! {
    become_reaper();
    extern "C" fn orphaned(_: libc::c_int) {
        ORPHANED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    install(libc::SIGUSR2, orphaned as libc::sighandler_t);
    // SAFETY: plain prctl and getppid calls.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGUSR2, 0, 0, 0);
        if libc::getppid() != outer {
            ORPHANED.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    // The stand-in recorded both reapers before this byte (or its end) arrives.
    let mut go = [0u8; 1];
    // SAFETY: reading one byte into a local buffer, then closing the pipe.
    let ready = unsafe {
        let read = libc::read(go_read, go.as_mut_ptr().cast(), 1);
        libc::close(go_read);
        read == 1
    };
    if !ready || ORPHANED.load(std::sync::atomic::Ordering::SeqCst) {
        // SAFETY: ends this process without running the parent's exit handlers.
        unsafe { libc::_exit(1) }
    }
    use std::os::unix::process::CommandExt as _;
    let started = std::process::Command::new(&program[0])
        .arg0(&program[1])
        .args(&program[2..])
        .env_remove(portable_pty::cmdbuilder::PANE_REAPER_RECORD_ENV)
        // The pane's process group, which the terminal's job control and hangup address.
        .process_group(stand_in)
        .spawn();
    let child = match started {
        Ok(child) => child.id() as libc::pid_t,
        Err(_) => {
            // As a shell reports a program it could not run.
            send(status_write, b'S', 127 << 8);
            // SAFETY: ends this process without running the parent's exit handlers.
            unsafe { libc::_exit(0) }
        }
    };
    send(status_write, b'P', child);
    // Only now: the program does not inherit it. A stand-in that is gone must not end this reaper.
    // SAFETY: setting a disposition.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    detach_stdio();
    let mut reported = false;
    let mut killed = false;
    loop {
        if ORPHANED.load(std::sync::atomic::Ordering::SeqCst) && !killed {
            killed = true;
            // SAFETY: getpid has no preconditions.
            kill_descendants(unsafe { libc::getpid() });
        }
        let mut status = 0;
        // SAFETY: waits for any child; `status` is a valid out pointer.
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if pid == child && !reported {
            reported = true;
            send(status_write, b'S', status);
            // SAFETY: closing a descriptor this process owns.
            unsafe { libc::close(status_write) };
        }
    }
    // SAFETY: ends this process without running the parent's exit handlers.
    unsafe { libc::_exit(0) }
}

/// Makes this process a child subreaper that no process of the same user may trace or read, in a
/// process group of its own.
fn become_reaper() {
    // SAFETY: plain prctl and setpgid calls.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        libc::setpgid(0, 0);
    }
}

/// Reaps every child until none is left, telling `on_exit` about each.
fn reap(mut on_exit: impl FnMut(libc::pid_t, libc::c_int)) {
    loop {
        let mut status = 0;
        // SAFETY: waits for any child; `status` is a valid out pointer.
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return;
        }
        on_exit(pid, status);
    }
}

/// Kills every live process below `root` until none is left: a subreaper adopts the children of
/// the processes it kills, so each round finds them.
fn kill_descendants(root: libc::pid_t) {
    loop {
        let below = descendants(root);
        if below.is_empty() {
            return;
        }
        for pid in below {
            // SAFETY: a plain signal to a pid.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        // Reap what died so the next round does not count it again.
        loop {
            let mut status = 0;
            // SAFETY: as above, without blocking.
            if unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } <= 0 {
                break;
            }
        }
    }
}

/// The live (not zombie) processes below `root`, from `/proc`.
fn descendants(root: libc::pid_t) -> Vec<libc::pid_t> {
    let mut parents = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(after) = stat.rfind(')').map(|end| &stat[end + 1..]) else {
            continue;
        };
        let mut fields = after.split_whitespace();
        let (Some(state), Some(ppid)) = (fields.next(), fields.next()) else {
            continue;
        };
        if let Ok(ppid) = ppid.parse::<libc::pid_t>() {
            parents.push((pid, ppid, state == "Z"));
        }
    }
    let mut found = vec![root];
    let mut index = 0;
    while index < found.len() {
        let parent = found[index];
        for (pid, ppid, _) in &parents {
            if *ppid == parent && !found.contains(pid) {
                found.push(*pid);
            }
        }
        index += 1;
    }
    found
        .into_iter()
        .skip(1)
        .filter(|pid| !parents.iter().any(|(p, _, zombie)| p == pid && *zombie))
        .collect()
}

/// Kills the reapers of a pane that cannot be recorded.
fn kill_reapers(outer: libc::pid_t, inner: Option<libc::pid_t>) {
    // SAFETY: plain signals to pids.
    unsafe {
        if let Some(inner) = inner {
            libc::kill(inner, libc::SIGKILL);
        }
        libc::kill(outer, libc::SIGKILL);
    }
}

/// A pipe whose ends close on exec, so the program never inherits them.
fn pipe() -> (libc::c_int, libc::c_int) {
    let mut fds = [-1; 2];
    // SAFETY: `fds` is a valid two-element buffer.
    unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    (fds[0], fds[1])
}

/// One message on the status pipe: a tag and a value, five bytes, written at once.
fn send(fd: libc::c_int, tag: u8, value: libc::c_int) {
    let mut buffer = [0u8; 5];
    buffer[0] = tag;
    buffer[1..].copy_from_slice(&value.to_ne_bytes());
    // SAFETY: writing a local buffer; five bytes are below PIPE_BUF, so the write is atomic.
    unsafe { libc::write(fd, buffer.as_ptr().cast(), buffer.len()) };
}

struct Reader(libc::c_int);

impl Reader {
    fn next(&mut self) -> Option<(u8, libc::c_int)> {
        let mut buffer = [0u8; 5];
        let mut filled = 0;
        while filled < buffer.len() {
            // SAFETY: reading into the unfilled part of a local buffer.
            let read = unsafe {
                libc::read(
                    self.0,
                    buffer[filled..].as_mut_ptr().cast(),
                    buffer.len() - filled,
                )
            };
            if read < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if read <= 0 {
                return None;
            }
            filled += read as usize;
        }
        let mut value = [0u8; 4];
        value.copy_from_slice(&buffer[1..]);
        Some((buffer[0], libc::c_int::from_ne_bytes(value)))
    }
}

/// Points this process's standard streams at `/dev/null`, so it holds the pane's terminal no more.
fn detach_stdio() {
    // SAFETY: opening /dev/null and duplicating it over the three standard descriptors.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            for fd in 0..3 {
                libc::dup2(null, fd);
            }
            if null > 2 {
                libc::close(null);
            }
        }
    }
}

/// Writes `text` to a new file only this user can read.
fn write_private(path: &std::path::Path, text: &str) -> bool {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use portable_pty::CommandBuilder;

    /// Waits up to `limit` for `pid` to end, by its pidfd: true when it ended.
    fn ends_within(pid: u32, limit: std::time::Duration) -> bool {
        // SAFETY: plain syscalls on a pid and the descriptor they return.
        unsafe {
            let fd = libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) as libc::c_int;
            if fd < 0 {
                return true;
            }
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = libc::poll(&mut poll, 1, limit.as_millis() as libc::c_int);
            libc::close(fd);
            ready == 1
        }
    }

    fn parent(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat[stat.rfind(')')? + 1..]
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    fn holds_a_terminal(pid: u32) -> bool {
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .any(|target| {
                target.starts_with("/dev/pts") || target == std::path::Path::new("/dev/ptmx")
            })
    }

    /// A pane without a cgroup runs below its reapers (review round 4, M2; batch 5): a process that
    /// leaves it by a double fork, ignoring the hangup as `nohup` does, stays below a recorded reaper after the pane ended, the reapers hold
    /// no terminal, the pane reports its program's exit code, and killing either reaper from
    /// inside the pane kills the leaver instead of freeing it. On a397207f2 there was no reaper:
    /// `pane_reaper` did not exist and such a pane was refused (`VAULT_OFF_UNMARKABLE`).
    #[test]
    fn a_leaver_stays_below_a_recorded_reaper_and_dies_with_a_killed_reaper() {
        for (killed, name) in [(1usize, "inner"), (0, "outer")] {
            let dir = tempfile::tempdir().expect("a temp dir");
            let record = dir.path().join("pane.reaper");
            let leaver_file = dir.path().join("leaver");
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize::default())
                .expect("a pty");
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.arg("-c");
            cmd.arg(format!(
                "(trap '' HUP; sleep 300 </dev/null >/dev/null 2>&1 & echo $! > '{}'); exit 7",
                leaver_file.display()
            ));
            cmd.set_inherited_mark(super::mark(record.clone()));
            let mut child = pair.slave.spawn_command(cmd).expect("the pane starts");
            drop(pair.slave);
            let status = child.wait().expect("the pane ends");
            assert_eq!(status.exit_code(), 7, "{name}: the program's exit code");

            let reapers = super::read_record(&record);
            assert_eq!(reapers.len(), 2, "{name}: both reapers are recorded");
            for (pid, started) in &reapers {
                assert!(started.is_some(), "{name}: reaper {pid} has a start time");
                assert_eq!(
                    ferryx_foundation::util::process_start_time(*pid),
                    *started,
                    "{name}: reaper {pid} outlives the pane"
                );
                assert!(
                    !holds_a_terminal(*pid),
                    "{name}: reaper {pid} holds the terminal"
                );
            }
            let leaver: u32 = std::fs::read_to_string(&leaver_file)
                .expect("the leaver's pid")
                .trim()
                .parse()
                .expect("a pid");
            assert_eq!(
                parent(leaver),
                Some(reapers[1].0),
                "{name}: the leaver is reparented to the inner reaper"
            );

            // SAFETY: a plain signal to a pid this test started.
            unsafe { libc::kill(reapers[killed].0 as libc::pid_t, libc::SIGKILL) };
            assert!(
                ends_within(leaver, std::time::Duration::from_secs(10)),
                "{name}: killing a reaper freed the leaver"
            );
            for (pid, _) in &reapers {
                assert!(
                    ends_within(*pid, std::time::Duration::from_secs(10)),
                    "{name}: reaper {pid} outlives its last descendant"
                );
            }
        }
    }

    /// The reapers end with the pane's last process: nothing is kept alive that was not before.
    #[test]
    fn the_reapers_end_with_the_panes_last_process() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let record = dir.path().join("pane.reaper");
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("a pty");
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg("exit 0");
        cmd.set_inherited_mark(super::mark(record.clone()));
        let mut child = pair.slave.spawn_command(cmd).expect("the pane starts");
        drop(pair.slave);
        assert_eq!(child.wait().expect("the pane ends").exit_code(), 0);
        let reapers = super::read_record(&record);
        assert_eq!(reapers.len(), 2);
        for (pid, _) in reapers {
            assert!(
                ends_within(pid, std::time::Duration::from_secs(10)),
                "reaper {pid} lingers"
            );
        }
    }
}
