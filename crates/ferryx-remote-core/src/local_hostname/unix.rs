//! Linux and other Unix: the system hostname from `gethostname(2)`.
//!
//! Avahi and systemd-resolved answer mDNS for the first label of this name, so the
//! parent module keeps only that label before appending `.local`.

pub(super) fn read_raw_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a valid, writable buffer of exactly `buf.len()` bytes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = std::str::from_utf8(&buf[..len]).ok()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}
