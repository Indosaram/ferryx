use std::io;
#[path = "drain.rs"]
mod drain;

#[cfg(target_os = "macos")]
const PROC_PGRP_ONLY: u32 = 2;
#[cfg(target_os = "macos")]
const PID_SLACK: usize = 32;
#[cfg(target_os = "macos")]
const MAX_PGRP_PIDS: usize = 65536;

#[cfg(target_os = "macos")]
fn pid_buffer_len(needed_bytes: usize) -> io::Result<usize> {
    let needed_pids = needed_bytes.div_ceil(std::mem::size_of::<i32>());
    if needed_pids >= MAX_PGRP_PIDS {
        return Err(io::Error::other("Git group inventory exceeded limit"));
    }
    Ok(needed_pids.saturating_add(PID_SLACK).min(MAX_PGRP_PIDS))
}

pub(super) struct Owner(libc::pid_t);
pub(super) struct Exit(libc::pid_t);

impl Owner {
    pub fn prepare(command: &mut tokio::process::Command) -> io::Result<Self> {
        // setpgid runs in the child before exec; never infer a group from a PID
        // for a command that was spawned in the daemon's own process group.
        command.process_group(0);
        Ok(Self(0))
    }

    pub fn attach(mut self, child: &tokio::process::Child) -> io::Result<Self> {
        let pid = child.id().expect("spawned Git PID") as libc::pid_t;
        let group = unsafe { libc::getpgid(pid) };
        if group == -1 {
            let error = io::Error::last_os_error();
            // macOS answers ESRCH for a child that already ended. `process_group(0)` ran before
            // its exec and nothing has reaped it, so its PID still names the owned group.
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        } else if group != pid {
            return Err(io::Error::other(
                "Git did not enter its owned process group",
            ));
        }
        self.0 = pid;
        Ok(self)
    }

    pub fn exit_observer(&self) -> Exit {
        Exit(self.0)
    }

    pub fn terminate(&self) -> io::Result<()> {
        self.signal()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let members = drain::members(self.0)?;
            if members.is_empty() {
                return Ok(());
            }
            let watches = members
                .into_iter()
                .map(|pid| {
                    let watch = drain::subscribe(pid)?;
                    // A disappearing member's PID could be reused between inventory
                    // and subscription. Never wait on that unrelated replacement.
                    if unsafe { libc::getpgid(pid) } != self.0 {
                        return Ok(None);
                    }
                    Ok(watch)
                })
                .collect::<io::Result<Vec<_>>>()?;
            self.signal()?;
            for watch in watches.into_iter().flatten() {
                drain::wait(watch, deadline)?;
            }
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Git group drain deadline",
                ));
            }
        }
    }

    fn signal(&self) -> io::Result<()> {
        if unsafe { libc::kill(-self.0, libc::SIGKILL) } == -1 {
            let error = io::Error::last_os_error();
            #[cfg(target_os = "macos")]
            if error.raw_os_error() == Some(libc::EPERM) && self.only_zombies()? {
                return Ok(());
            }
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn only_zombies(&self) -> io::Result<bool> {
        // Darwin killpg reports EPERM for a group containing only zombies.
        // Do not blanket-ignore EPERM: inspect this exact anchored group.
        const PID_SIZE: usize = std::mem::size_of::<i32>();
        let needed =
            unsafe { libc::proc_listpids(PROC_PGRP_ONLY, self.0 as u32, std::ptr::null_mut(), 0) };
        if needed < 0 {
            return Err(io::Error::last_os_error());
        }
        if needed == 0 {
            return Ok(true);
        }
        let mut capacity = pid_buffer_len(needed as usize)?;
        let (pids, bytes) = loop {
            let mut pids = vec![0i32; capacity];
            let bytes = unsafe {
                libc::proc_listpids(
                    PROC_PGRP_ONLY,
                    self.0 as u32,
                    pids.as_mut_ptr().cast(),
                    (pids.len() * PID_SIZE) as i32,
                )
            };
            if bytes < 0 {
                return Err(io::Error::last_os_error());
            }
            if bytes == 0 {
                return Ok(true);
            }
            if (bytes as usize) < pids.len() * PID_SIZE {
                break (pids, bytes as usize);
            }
            if capacity >= MAX_PGRP_PIDS {
                return Err(io::Error::other("Git group inventory exceeded limit"));
            }
            capacity = capacity.saturating_mul(2).min(MAX_PGRP_PIDS);
        };
        for pid in pids
            .into_iter()
            .take(bytes / PID_SIZE)
            .filter(|pid| *pid > 0)
        {
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of_val(&info) as i32;
            if unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                )
            } != size
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    continue;
                }
                return Err(error);
            }
            #[cfg(test)]
            eprintln!(
                "A08 Darwin EPERM owned_pgid={} pid={pid} actual_pgid={} uid={} status={}",
                self.0, info.pbi_pgid, info.pbi_uid, info.pbi_status
            );
            if info.pbi_pgid != self.0 as u32 || info.pbi_status != libc::SZOMB {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Exit {
    pub fn wait(self) -> io::Result<()> {
        // Event observation retains the unreaped leader as the ownership anchor.
        // Unlike blocking waitid, the worker itself has a finite lifetime even
        // if signaling fails and its async caller times out.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
        if let Some(watch) = drain::subscribe(self.0)? {
            drain::wait(watch, deadline)?;
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn pid_buffer_len_allocates_needed_plus_slack_and_enforces_limit() {
        assert_eq!(pid_buffer_len(4).unwrap(), 1 + PID_SLACK);
        assert_eq!(pid_buffer_len(12).unwrap(), 3 + PID_SLACK);
        assert_eq!(
            pid_buffer_len((MAX_PGRP_PIDS - 1) * std::mem::size_of::<i32>()).unwrap(),
            MAX_PGRP_PIDS
        );
        assert!(pid_buffer_len(MAX_PGRP_PIDS * std::mem::size_of::<i32>()).is_err());
    }
}

#[cfg(test)]
mod ended_child_tests {
    use super::*;

    /// Waits for the exit of `pid` and leaves it unreaped.
    fn wait_unreaped(pid: u32) {
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let waited = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if waited == 0 {
                return;
            }
            let error = io::Error::last_os_error();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
        }
    }

    #[tokio::test]
    async fn a_child_that_ended_before_attach_keeps_its_result_and_its_helpers_are_ended() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", "sleep 600 >/dev/null 2>&1 & echo done"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        let owner = Owner::prepare(&mut command).unwrap();
        let child = command.spawn().unwrap();
        let pid = child.id().unwrap();
        wait_unreaped(pid);

        let owner = owner.attach(&child).expect("an ended child is attached");
        owner.exit_observer().wait().expect("its exit is observed");
        assert_eq!(
            drain::members(pid as i32).unwrap().len(),
            1,
            "the helper outlives the leader"
        );
        owner.terminate().expect("the helper is ended");
        assert!(drain::members(pid as i32).unwrap().is_empty());

        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success(), "{:?}", output.status);
        assert_eq!(output.stdout, b"done\n");
    }
}
