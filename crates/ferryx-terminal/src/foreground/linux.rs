//! The Linux process listing the foreground observer classifies panes against, read from
//! `/proc` instead of a `ps` fork.
use super::Process;
use std::os::unix::fs::MetadataExt;

/// Every process: pid, parent, process group and controlling terminal from `/proc/<pid>/stat`.
/// The command line is read later, only for the rows a classification inspects. The path and line
/// buffers are reused across the walk, which visits every process on the host.
pub(super) fn sample() -> std::io::Result<Vec<Process>> {
    let mut processes = Vec::new();
    let mut buffers = StatBuffers::default();
    for entry in std::fs::read_dir("/proc")? {
        let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // A process that exited since the directory was read is no row.
        processes.extend(buffers.row(pid));
    }
    Ok(processes)
}

/// One process's row as `/proc/<pid>/stat` shows it now, `None` once it is gone.
pub(super) fn row(pid: u32) -> Option<Process> {
    StatBuffers::default().row(pid)
}

#[derive(Default)]
struct StatBuffers {
    path: String,
    line: Vec<u8>,
}

impl StatBuffers {
    /// Reads the stat line with one open and normally one read: no size probe first (the
    /// kernel reports 0 for proc files anyway), and the read stops at the line's newline. The
    /// leader thread's own stat carries the same pid, comm, parent, group, terminal and start
    /// time as the process's, without the kernel summing every thread's times for it; the
    /// process file is the fallback when the leader's entry cannot be opened.
    fn row(&mut self, pid: u32) -> Option<Process> {
        use std::fmt::Write as _;
        use std::io::Read as _;
        self.path.clear();
        write!(self.path, "/proc/{pid}/task/{pid}/stat").ok()?;
        let mut file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(_) => {
                self.path.clear();
                write!(self.path, "/proc/{pid}/stat").ok()?;
                std::fs::File::open(&self.path).ok()?
            }
        };
        self.line.clear();
        let mut chunk = [0u8; 1024];
        loop {
            match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    self.line.extend_from_slice(&chunk[..read]);
                    if self.line.last() == Some(&b'\n') {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
        Some(parse_stat(pid, std::str::from_utf8(&self.line).ok()?))
    }
}

/// One `/proc/<pid>/stat` line: `pid (comm) state ppid pgrp session tty_nr ... starttime ...`. The comm may
/// itself contain spaces and parentheses, so the fields are read after its last `)`. A field
/// that does not parse stays unknown, which the classification counts as company.
fn parse_stat(pid: u32, stat: &str) -> Process {
    let (name, rest) = match (stat.find('('), stat.rfind(')')) {
        (Some(open), Some(close)) if open < close => (&stat[open + 1..close], &stat[close + 1..]),
        _ => ("", ""),
    };
    // The fields after the comm, read in order: `skip` passes over the fields before the wanted
    // one, so a field that does not parse still keeps the later ones at their positions.
    let mut fields = rest.split_ascii_whitespace();
    let exited = matches!(fields.next(), Some("Z" | "X" | "x"));
    let mut next = |skip: usize| fields.nth(skip).and_then(|value| value.parse::<i64>().ok());
    let parent = next(0);
    let pgid = next(0);
    let tty = next(1);
    // starttime, field 22: clock ticks since boot.
    let started = next(14);
    Process {
        pid: Some(pid),
        parent: parent.and_then(|value| u32::try_from(value).ok()),
        pgid: pgid.and_then(|value| u32::try_from(value).ok()),
        tty: tty.and_then(terminal_device),
        name: name.to_string(),
        started: started.and_then(|value| u64::try_from(value).ok()),
        exited,
        command: std::sync::OnceLock::new(),
    }
}

/// `tty_nr` as a `dev_t`: the minor number is in bits 31-20 and 7-0, the major in bits 15-8
/// (proc(5)). 0 is no controlling terminal.
fn terminal_device(tty_nr: i64) -> Option<u64> {
    let nr = u32::try_from(tty_nr).ok().filter(|nr| *nr != 0)?;
    let major = (nr >> 8) & 0xfff;
    let minor = (nr & 0xff) | ((nr >> 12) & 0xfff00);
    Some(libc::makedev(major, minor) as u64)
}

/// The process's command line from `/proc/<pid>/cmdline`, its arguments joined by spaces as `ps`
/// shows them; `None` when it is empty (a kernel thread or a zombie) or unreadable.
pub(super) fn command_line(pid: u32) -> Option<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
    (!bytes.is_empty()).then(|| String::from_utf8_lossy(bytes).replace('\0', " "))
}

/// The device number of the pane's terminal, in the encoding [`terminal_device`] produces.
pub(super) fn pane_tty(path: &std::path::Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|meta| meta.rdev())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_fields_are_read_after_a_comm_with_spaces_and_parentheses() {
        // pts/3 is major 136, minor 3: tty_nr 34819.
        let row = parse_stat(
            42,
            "42 (a) b (c)) S 7 42 42 34819 42 4194304 0 0 0 0 1 2 0 0 20 0 1 0 98765 0",
        );
        assert_eq!(row.name, "a) b (c)");
        assert_eq!((row.parent, row.pgid), (Some(7), Some(42)));
        assert_eq!(row.started, Some(98765));
        assert!(!row.exited);
        assert!(parse_stat(44, "44 (node) Z 7 42 42 34819 42").exited);
        assert_eq!(row.tty, Some(libc::makedev(136, 3) as u64));
        let detached = parse_stat(43, "43 (kworker/0:1) I 2 0 0 0 -1 0");
        assert_eq!(detached.tty, None);
    }

    #[test]
    fn a_high_minor_pseudo_terminal_decodes_like_its_device_node() {
        // pts/300: major 136 + 300 / 256 = 137, minor 300 % 256 = 44.
        let nr = (137 << 8) | 44;
        assert_eq!(terminal_device(nr), Some(libc::makedev(137, 44) as u64));
        // A minor past 255 spills into bits 31-20.
        let nr = (4 << 8) | 0x34 | (0x12 << 20);
        assert_eq!(terminal_device(nr), Some(libc::makedev(4, 0x1234) as u64));
    }
}
