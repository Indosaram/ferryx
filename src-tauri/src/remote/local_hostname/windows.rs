//! Windows: the NetBIOS computer name from `COMPUTERNAME`.
//!
//! Windows 10+ answers mDNS for its computer name, which is a single label already;
//! the parent module lowercases and validates it.

pub(super) fn read_raw_hostname() -> Option<String> {
    let name = std::env::var("COMPUTERNAME").ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}
