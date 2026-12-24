//! This machine's multicast DNS name (`<label>.local`), discovered per platform.
//!
//! Each platform module only reads the raw name the OS reports; everything that decides
//! whether that name may be published lives here and is pure, so it is tested on every
//! target. A name that cannot be turned into a single valid DNS label is never guessed
//! at: discovery returns `None` and the host simply publishes no mDNS route.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
use self::macos::read_raw_hostname;
#[cfg(all(unix, not(target_os = "macos")))]
use self::unix::read_raw_hostname;
#[cfg(windows)]
use self::windows::read_raw_hostname;

/// Platforms with no known hostname source publish no mDNS route.
#[cfg(not(any(unix, windows)))]
fn read_raw_hostname() -> Option<String> {
    None
}

/// RFC 1035 section 2.3.4: a label is at most 63 octets.
pub const MAX_LABEL_LEN: usize = 63;

/// The multicast DNS top-level domain (RFC 6762).
pub const MDNS_SUFFIX: &str = ".local";

/// Turns an OS-reported hostname into one lowercase letter-digit-hyphen DNS label.
///
/// Only the first dot-separated label is kept (a `host.local` or `host.corp.example`
/// name resolves by its first label over mDNS). Spaces and underscores become hyphens,
/// as macOS does when it derives `LocalHostName`; any other character outside the
/// LDH set means the name would not resolve as written, so it is refused rather than
/// rewritten into a different machine's name. A leading digit is accepted per the
/// RFC 1123 relaxation of RFC 1035, which every mDNS responder follows.
pub fn sanitize_rfc1035_label(raw: &str) -> Option<String> {
    let first = raw.trim().split('.').next()?;
    let mut label = String::with_capacity(first.len());
    for ch in first.chars() {
        let mapped = match ch {
            'a'..='z' | '0'..='9' => ch,
            'A'..='Z' => ch.to_ascii_lowercase(),
            '-' | '_' | ' ' => '-',
            _ => return None,
        };
        if mapped == '-' && label.ends_with('-') {
            continue;
        }
        label.push(mapped);
    }
    let trimmed = label.trim_matches('-');
    if trimmed.is_empty() || trimmed.len() > MAX_LABEL_LEN || trimmed == "localhost" {
        return None;
    }
    Some(trimmed.to_owned())
}

/// True when `label` is already a publishable label (the sanitizer's fixed point).
pub fn is_valid_label(label: &str) -> bool {
    sanitize_rfc1035_label(label).as_deref() == Some(label)
}

/// `<label>.local` for a valid label, `None` otherwise.
pub fn mdns_host_name(label: &str) -> Option<String> {
    is_valid_label(label).then(|| format!("{label}{MDNS_SUFFIX}"))
}

/// The sanitized local hostname label, read synchronously.
///
/// On macOS this spawns `scutil`, so async callers must use [`local_mdns_host_name`],
/// which moves the read onto a blocking thread.
pub fn local_hostname_label_blocking() -> Option<String> {
    read_raw_hostname().and_then(|raw| sanitize_rfc1035_label(&raw))
}

/// `<label>.local` for this machine, read synchronously. See [`local_hostname_label_blocking`].
pub fn local_mdns_host_name_blocking() -> Option<String> {
    local_hostname_label_blocking().and_then(|label| mdns_host_name(&label))
}

/// `<label>.local` for this machine, read off the async runtime. `None` on any failure.
pub async fn local_mdns_host_name() -> Option<String> {
    ferryx_foundation::blocking::run_blocking(|| Ok(local_mdns_host_name_blocking()))
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(raw: &str) -> Option<String> {
        sanitize_rfc1035_label(raw)
    }

    #[test]
    fn lowercases_and_keeps_only_the_first_label() {
        assert_eq!(
            label("Indos-MacBook-Pro").as_deref(),
            Some("indos-macbook-pro")
        );
        assert_eq!(label("build01.local").as_deref(), Some("build01"));
        assert_eq!(
            label("  omarchy.corp.example \n").as_deref(),
            Some("omarchy")
        );
    }

    #[test]
    fn maps_spaces_and_underscores_to_single_hyphens() {
        assert_eq!(label("Indo  Mac__mini").as_deref(), Some("indo-mac-mini"));
        assert_eq!(label("-edge-").as_deref(), Some("edge"));
    }

    #[test]
    fn refuses_names_that_cannot_be_one_label() {
        for raw in [
            "",
            "   ",
            "---",
            ".",
            "localhost",
            "LOCALHOST.localdomain",
            "Indo's Mac",
            "caf\u{e9}",
            "a/b",
            "host:1",
        ] {
            assert_eq!(label(raw), None, "{raw:?}");
        }
        let longest = "a".repeat(MAX_LABEL_LEN);
        assert_eq!(label(&longest).map(|l| l.len()), Some(MAX_LABEL_LEN));
        assert_eq!(label(&"a".repeat(MAX_LABEL_LEN + 1)), None);
    }

    #[test]
    fn accepts_a_leading_digit_per_rfc_1123() {
        assert_eq!(label("2024-MBP").as_deref(), Some("2024-mbp"));
    }

    #[test]
    fn builds_the_mdns_name_only_from_a_valid_label() {
        assert_eq!(
            mdns_host_name("maho-mac").as_deref(),
            Some("maho-mac.local")
        );
        assert_eq!(mdns_host_name("Maho-Mac"), None);
        assert_eq!(mdns_host_name("maho.local"), None);
        assert_eq!(mdns_host_name(""), None);
    }

    #[test]
    fn discovery_never_yields_an_invalid_name() {
        if let Some(name) = local_mdns_host_name_blocking() {
            let label = name.strip_suffix(MDNS_SUFFIX).expect(".local suffix");
            assert!(is_valid_label(label), "{name}");
        }
    }
}
