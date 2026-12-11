//! macOS: the Bonjour name from `scutil --get LocalHostName`.
//!
//! `LocalHostName` is the exact label macOS answers to over mDNS, which may differ from
//! the BSD hostname (that one can be a DHCP-assigned or corporate name). When it is unset
//! `scutil` exits non-zero and the BSD hostname is used instead. This spawns a process, so
//! it is reached only through the blocking readers in the parent module.

use std::process::{Command, Stdio};

const SCUTIL: &str = "/usr/sbin/scutil";

pub(super) fn read_raw_hostname() -> Option<String> {
    scutil_local_host_name().or_else(super::unix::read_raw_hostname)
}

fn scutil_local_host_name() -> Option<String> {
    let output = Command::new(SCUTIL)
        .args(["--get", "LocalHostName"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8(output.stdout).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}
