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
//! Killing one reaper from inside the pane does not free its descendants: if the inner reaper
//! dies by a signal, its orphans are reparented to the outer one, which kills every process below
//! it; if the outer one dies, the inner one is told (`PR_SET_PDEATHSIG`) and kills every process
//! below itself. Killing both in the same instant would leave orphans to init, so the program and
//! every process it starts run under a seccomp filter ([`guard`]) that refuses to signal either
//! reaper or its process group, by any call that names a pid (`kill`, `kill(-1)`, `tkill`,
//! `tgkill`, `rt_[tg]sigqueueinfo`, `pidfd_open`, `F_SETOWN` with a signal) or a pidfd
//! (`pidfd_send_signal`, whose pidfd may also be an opened `/proc/<pid>`), and to lower their
//! resource limits. A filter is inherited across `fork`, `execve` and `setsid` and can never be
//! removed. The reapers are not dumpable, so `ptrace` and `/proc/<pid>` writes already fail.
//!
//! A filter needs `no_new_privs` (`PR_SET_NO_NEW_PRIVS`), which the program and its descendants
//! then keep: in such a pane `sudo`, `su`, `pkexec` and file capabilities do not raise privileges
//! (`sudo` answers that the "no new privileges" flag is set). Only vault-off panes on hosts with no
//! writable cgroup run this way; a host whose kernel has no seccomp filters refuses those panes
//! (`VAULT_OFF_UNMARKABLE`). Not covered: a process the pane has another service of the user
//! start (`systemd-run --user`, a tmux server started elsewhere, cron) runs outside the pane, as
//! it does outside a cgroup or a macOS seatbelt profile.

use std::ffi::OsString;
use std::path::PathBuf;

/// The hidden subcommand the pane child runs.
pub const SUBCOMMAND: &str = "__ferryx-pane-reaper";

/// The mark of a vault-off pane that runs below a reaper which records itself in `record`, or
/// `None` when the reapers cannot be guarded ([`guard::available`]).
///
/// The stand-in is this process's own image (`/proc/self/exe`, resolved by the forked child at
/// `execve`), not the path it was started from: an update replaces that path while the daemon
/// runs, and the replaced file is gone (`current_exe` then names `<path> (deleted)`) or holds
/// another build.
pub(crate) fn mark(record: PathBuf) -> Option<portable_pty::cmdbuilder::InheritedMark> {
    // Keeps the constructor below linked into every binary that can start a reaper pane.
    let _linked: fn() = reaper_entry;
    if !guard::available() {
        return None;
    }
    Some(portable_pty::cmdbuilder::InheritedMark::Reaper {
        program: PathBuf::from("/proc/self/exe"),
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
    // SAFETY: getpid has no preconditions.
    let filter = guard::filter(outer, unsafe { libc::getpid() });
    let mut command = std::process::Command::new(&program[0]);
    command
        .arg0(&program[1])
        .args(&program[2..])
        .env_remove(portable_pty::cmdbuilder::PANE_REAPER_RECORD_ENV)
        // The pane's process group, which the terminal's job control and hangup address.
        .process_group(stand_in);
    // SAFETY: the closure only makes two prctl calls on a filter built before the fork.
    unsafe {
        command.pre_exec(move || guard::install(&filter));
    }
    let started = command.spawn();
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

/// The seccomp filter that keeps a pane's processes from signalling its two reapers.
mod guard {
    /// `AUDIT_ARCH_*` of the architectures the filter is written for.
    #[cfg(target_arch = "x86_64")]
    const ARCH: Option<u32> = Some(0xc000_003e);
    #[cfg(target_arch = "aarch64")]
    const ARCH: Option<u32> = Some(0xc000_00b7);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const ARCH: Option<u32> = None;
    /// x32 system calls on x86_64 carry this bit and the native architecture.
    const X32_BIT: u32 = 0x4000_0000;
    const F_SETOWN: u32 = 8;
    const F_SETOWN_EX: u32 = 15;
    const FIOSETOWN: u32 = 0x8901;
    const SIOCSPGRP: u32 = 0x8902;
    /// `struct seccomp_data`: the call number, the architecture, then the six arguments as
    /// 64-bit words from offset 16. Only the low word of an argument is read: the kernel takes
    /// pids, commands and resources as 32-bit ints, so the high word cannot change the call.
    const NR: u32 = 0;
    const ARCH_OFFSET: u32 = 4;
    const fn arg(index: u32) -> u32 {
        16 + 8 * index
    }

    /// Whether this kernel applies seccomp filters that answer with an errno, on an architecture
    /// the filter is written for.
    pub(super) fn available() -> bool {
        let action = libc::SECCOMP_RET_ERRNO;
        // SAFETY: SECCOMP_GET_ACTION_AVAIL reads one u32 the pointer names.
        ARCH.is_some()
            && unsafe {
                libc::syscall(
                    libc::SYS_seccomp,
                    libc::SECCOMP_GET_ACTION_AVAIL,
                    0,
                    &action as *const u32,
                )
            } == 0
    }

    #[derive(Clone, Copy)]
    enum Op {
        Load(u32),
        Return(u32),
        /// Jump to the first label when the accumulator equals `k`, else to the second.
        Equal(u32, usize, usize),
        /// Jump to the first label when the accumulator has any bit of `k`, else to the second.
        Bits(u32, usize, usize),
        Label(usize),
    }

    /// The filter for a program below the reapers `outer` and `inner`: refuses (EPERM) every call
    /// that would signal either of them or its process group, or lower their limits; answers
    /// `pidfd_send_signal` with ENOSYS, so callers fall back to `kill`; and refuses every call of
    /// another architecture or ABI, which the filter does not read.
    pub(super) fn filter(outer: libc::pid_t, inner: libc::pid_t) -> Vec<libc::sock_filter> {
        let deny = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
        let pids = [outer as u32, inner as u32];
        let groups = [
            outer as u32,
            inner as u32,
            outer.wrapping_neg() as u32,
            inner.wrapping_neg() as u32,
            u32::MAX, // -1: every process the caller may signal
        ];
        const DENY: usize = 0;
        const ALLOW: usize = 1;
        const ENOSYS: usize = 2;
        let mut next_label = 3;
        let mut label = || {
            next_label += 1;
            next_label - 1
        };
        let mut ops = vec![Op::Load(ARCH_OFFSET)];
        let native = label();
        ops.push(Op::Equal(ARCH.unwrap_or(0), native, DENY));
        ops.push(Op::Label(native));
        ops.push(Op::Load(NR));
        if cfg!(target_arch = "x86_64") {
            let plain = label();
            ops.push(Op::Bits(X32_BIT, DENY, plain));
            ops.push(Op::Label(plain));
        }
        // (call, [(argument, refused values)]): refused when any argument holds one of its values.
        let calls: [(libc::c_long, Vec<(u32, &[u32])>); 7] = [
            (libc::SYS_kill, vec![(0, &groups[..])]),
            (libc::SYS_tkill, vec![(0, &pids[..])]),
            (libc::SYS_tgkill, vec![(0, &pids[..]), (1, &pids[..])]),
            (libc::SYS_rt_sigqueueinfo, vec![(0, &groups[..])]),
            (
                libc::SYS_rt_tgsigqueueinfo,
                vec![(0, &pids[..]), (1, &pids[..])],
            ),
            (libc::SYS_pidfd_open, vec![(0, &pids[..])]),
            (libc::SYS_prlimit64, vec![(0, &pids[..])]),
        ];
        for (call, arguments) in calls {
            let other = label();
            let here = label();
            ops.push(Op::Equal(call as u32, here, other));
            ops.push(Op::Label(here));
            for (index, values) in arguments {
                ops.push(Op::Load(arg(index)));
                for value in values {
                    let not = label();
                    ops.push(Op::Equal(*value, DENY, not));
                    ops.push(Op::Label(not));
                }
            }
            ops.push(Op::Return(libc::SECCOMP_RET_ALLOW));
            ops.push(Op::Label(other));
            ops.push(Op::Load(NR));
        }
        // fcntl(F_SETOWN, pid or -group) aims a later SIGIO, or any signal F_SETSIG names, at a
        // process; F_SETOWN_EX and the ioctls take the target through a pointer the filter
        // cannot read, so they are refused whole.
        let not_fcntl = label();
        let fcntl = label();
        let setown = label();
        ops.push(Op::Equal(libc::SYS_fcntl as u32, fcntl, not_fcntl));
        ops.push(Op::Label(fcntl));
        ops.push(Op::Load(arg(1)));
        let not_ex = label();
        ops.push(Op::Equal(F_SETOWN_EX, DENY, not_ex));
        ops.push(Op::Label(not_ex));
        ops.push(Op::Equal(F_SETOWN, setown, ALLOW));
        ops.push(Op::Label(setown));
        ops.push(Op::Load(arg(2)));
        for value in &groups {
            let not = label();
            ops.push(Op::Equal(*value, DENY, not));
            ops.push(Op::Label(not));
        }
        ops.push(Op::Return(libc::SECCOMP_RET_ALLOW));
        ops.push(Op::Label(not_fcntl));
        ops.push(Op::Load(NR));
        let not_ioctl = label();
        let ioctl = label();
        ops.push(Op::Equal(libc::SYS_ioctl as u32, ioctl, not_ioctl));
        ops.push(Op::Label(ioctl));
        ops.push(Op::Load(arg(1)));
        let not_fio = label();
        ops.push(Op::Equal(FIOSETOWN, DENY, not_fio));
        ops.push(Op::Label(not_fio));
        ops.push(Op::Equal(SIOCSPGRP, DENY, ALLOW));
        ops.push(Op::Label(not_ioctl));
        ops.push(Op::Load(NR));
        let other = label();
        ops.push(Op::Equal(libc::SYS_pidfd_send_signal as u32, ENOSYS, other));
        ops.push(Op::Label(other));
        ops.push(Op::Label(ALLOW));
        ops.push(Op::Return(libc::SECCOMP_RET_ALLOW));
        ops.push(Op::Label(DENY));
        ops.push(Op::Return(deny));
        ops.push(Op::Label(ENOSYS));
        ops.push(Op::Return(libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32));
        assemble(&ops)
    }

    /// Resolves the labels into forward jumps.
    fn assemble(ops: &[Op]) -> Vec<libc::sock_filter> {
        let mut at = std::collections::HashMap::new();
        let mut position = 0usize;
        for op in ops {
            match op {
                Op::Label(label) => {
                    at.insert(*label, position);
                }
                _ => position += 1,
            }
        }
        let offset = |from: usize, label: &usize| -> u8 {
            let target = at[label];
            u8::try_from(target - from - 1).expect("the filter's jumps are short")
        };
        let mut program = Vec::new();
        for op in ops {
            let here = program.len();
            let (code, jt, jf, k) = match op {
                Op::Label(_) => continue,
                Op::Load(k) => (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, *k),
                Op::Return(k) => (libc::BPF_RET | libc::BPF_K, 0, 0, *k),
                Op::Equal(k, yes, no) => (
                    libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                    offset(here, yes),
                    offset(here, no),
                    *k,
                ),
                Op::Bits(k, yes, no) => (
                    libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K,
                    offset(here, yes),
                    offset(here, no),
                    *k,
                ),
            };
            program.push(libc::sock_filter {
                code: code as u16,
                jt,
                jf,
                k,
            });
        }
        program
    }

    /// Installs `filter` on this process, for good. Runs between fork and exec: two prctl calls
    /// on memory allocated before the fork.
    pub(super) fn install(filter: &[libc::sock_filter]) -> std::io::Result<()> {
        let program = libc::sock_fprog {
            len: filter.len() as libc::c_ushort,
            filter: filter.as_ptr().cast_mut(),
        };
        // SAFETY: plain prctl calls; `program` and the filter it points at outlive them.
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &program as *const libc::sock_fprog,
                ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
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

    /// sps N2: a leaver that kills both reapers back to back, before the outer one sees the
    /// inner one die, would be an unmarked orphan of init. The pane's filter refuses both
    /// signals: the reapers live on and the leaver stays below the inner one. On 44433dd01 the
    /// pane had no filter, both reapers died and the leaver was reparented away.
    #[test]
    fn a_leaver_cannot_kill_both_reapers() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let record = dir.path().join("pane.reaper");
        let leaver_file = dir.path().join("leaver");
        let kill_status = dir.path().join("kill");
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .expect("a pty");
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg(format!(
            "(trap '' HUP; sleep 300 </dev/null >/dev/null 2>&1 & echo $! > '{leaver}'); \
             pids=$(cut -d' ' -f1 '{record}' | tr '\\n' ' '); \
             kill -KILL $pids 2>/dev/null; echo $? > '{status}'; exit 7",
            leaver = leaver_file.display(),
            record = record.display(),
            status = kill_status.display(),
        ));
        cmd.set_inherited_mark(super::mark(record.clone()));
        let mut child = pair.slave.spawn_command(cmd).expect("the pane starts");
        drop(pair.slave);
        assert_eq!(child.wait().expect("the pane ends").exit_code(), 7);

        let refused: i32 = std::fs::read_to_string(&kill_status)
            .expect("the kill's status")
            .trim()
            .parse()
            .expect("a status");
        assert_ne!(refused, 0, "the pane signalled its reapers");
        let reapers = super::read_record(&record);
        assert_eq!(reapers.len(), 2);
        for (pid, started) in &reapers {
            assert_eq!(
                ferryx_foundation::util::process_start_time(*pid),
                *started,
                "reaper {pid} was killed from inside the pane"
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
            "the leaver left its reaper"
        );

        // From outside the pane a reaper can still be killed, and the leaver dies with it.
        // SAFETY: a plain signal to a pid this test started.
        unsafe { libc::kill(reapers[1].0 as libc::pid_t, libc::SIGKILL) };
        assert!(ends_within(leaver, std::time::Duration::from_secs(10)));
    }

    /// Set in the copy of this test binary that [`a_reaper_pane_starts_after_its_binary_is_replaced`]
    /// runs.
    const DELETED_SELF_ENV: &str = "FERRYX_TEST_REAPER_DELETED_SELF";

    /// sps N3: an update replaces the daemon's executable while it runs. The reaper starts from
    /// the running image, so a pane still starts after the file it was started from is gone.
    /// The test runs a copy of this binary that deletes itself first. On 44433dd01 the reaper
    /// was `current_exe()`, which then names `<copy> (deleted)`, and the pane failed to start.
    #[test]
    fn a_reaper_pane_starts_after_its_binary_is_replaced() {
        let name = "pane_reaper::tests::a_reaper_pane_starts_after_its_binary_is_replaced";
        if std::env::var_os(DELETED_SELF_ENV).is_some() {
            let exe = std::env::current_exe().expect("this test binary");
            std::fs::remove_file(&exe).expect("the copy deletes itself");
            let dir = tempfile::tempdir().expect("a temp dir");
            let record = dir.path().join("pane.reaper");
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize::default())
                .expect("a pty");
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.arg("-c");
            cmd.arg("exit 7");
            cmd.set_inherited_mark(super::mark(record.clone()));
            let mut child = pair.slave.spawn_command(cmd).expect("the pane starts");
            drop(pair.slave);
            assert_eq!(child.wait().expect("the pane ends").exit_code(), 7);
            assert_eq!(super::read_record(&record).len(), 2, "the reapers ran");
            return;
        }
        let dir = tempfile::tempdir().expect("a temp dir");
        let copy = dir.path().join("reaper-test-copy");
        std::fs::copy(std::env::current_exe().expect("this test binary"), &copy)
            .expect("a copy of this test binary");
        let output = std::process::Command::new(&copy)
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(DELETED_SELF_ENV, "1")
            .output()
            .expect("the copy runs");
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the copy: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
