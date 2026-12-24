//! Stable per-install device key sent with account enrollment.
//!
//! The key is a SHA-256 over the account origin, the OS machine id and the OS user, so the
//! account service can recognise a reinstall of the same install (a lost or regenerated
//! `identity.json`) without ever seeing the machine id. The raw id stays inside this module:
//! it is never logged, returned or persisted.
//!
//! No key is produced (enrollment then behaves as before) when the machine id cannot be read,
//! is a placeholder, the process runs in a Linux container (images share a baked machine id),
//! or `FERRYX_ENROLL_DEVICE_KEY=0` opts out (cloud sandbox slots set it).

use sha2::{Digest, Sha256};

const DOMAIN: &str = "ferryx-device-key-v1";
const OPT_OUT_ENV: &str = "FERRYX_ENROLL_DEVICE_KEY";

/// Process inputs, injectable so tests never mutate the environment or read the host id.
struct Sources<'a> {
    env: &'a dyn Fn(&str) -> Option<String>,
    in_container: &'a dyn Fn() -> bool,
    raw_id: &'a dyn Fn() -> Option<String>,
    user: &'a dyn Fn() -> Option<String>,
}

/// Whether `FERRYX_ENROLL_DEVICE_KEY=0` opts this process out of sending a device key.
pub fn device_key_disabled_by_env() -> bool {
    env_opts_out(|name| std::env::var(name).ok())
}

fn env_opts_out(env: impl Fn(&str) -> Option<String>) -> bool {
    env(OPT_OUT_ENV).is_some_and(|value| value.trim() == "0")
}

/// Lowercase hex device key for `account_origin`, or `None` when this install must not send one.
///
/// Blocking: it may read files, spawn `ioreg` or query the registry, so async callers wrap it
/// in `ferryx_foundation::blocking::run_blocking`.
pub fn device_key(account_origin: &str) -> Option<String> {
    let env = |name: &str| std::env::var(name).ok();
    device_key_from(
        account_origin,
        &Sources {
            env: &env,
            in_container: &platform::in_container,
            raw_id: &platform::raw_machine_id,
            user: &os_user,
        },
    )
}

fn device_key_from(account_origin: &str, sources: &Sources<'_>) -> Option<String> {
    let opted_out = env_opts_out(sources.env);
    if opted_out || (sources.in_container)() {
        return None;
    }
    let raw_id = (sources.raw_id)().as_deref().and_then(normalize_raw_id)?;
    let user = (sources.user)().filter(|user| !user.is_empty())?;
    let origin = crate::account::origin::normalize_account_origin(account_origin)
        .unwrap_or_else(|_| account_origin.trim_end_matches('/').to_string());
    Some(derive(&origin, &raw_id, &user))
}

fn derive(origin: &str, raw_id: &str, user: &str) -> String {
    Sha256::digest(format!("{DOMAIN}\0{origin}\0{raw_id}\0{user}").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Trimmed, lowercased machine id, or `None` for an empty, `uninitialized` or all-zero id.
fn normalize_raw_id(raw: &str) -> Option<String> {
    let id = raw.trim().to_lowercase();
    let placeholder =
        id.is_empty() || id == "uninitialized" || id.chars().all(|c| c == '0' || c == '-');
    (!placeholder).then_some(id)
}

#[cfg(any(target_os = "linux", test))]
fn linux_container(env: &dyn Fn(&str) -> Option<String>, exists: &dyn Fn(&str) -> bool) -> bool {
    exists("/.dockerenv")
        || exists("/run/.containerenv")
        || env("container").is_some_and(|value| !value.is_empty())
}

#[cfg(any(target_os = "macos", test))]
fn parse_ioreg_platform_uuid(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("\"IOPlatformUUID\"")?;
        let value = rest.trim_start().strip_prefix('=')?.trim();
        value
            .strip_prefix('"')?
            .strip_suffix('"')
            .map(str::to_string)
    })
}

/// The numeric uid: identical for the daemon and the CLI whatever their environment.
#[cfg(unix)]
fn os_user() -> Option<String> {
    // SAFETY: getuid has no preconditions and cannot fail.
    Some(unsafe { libc::getuid() }.to_string())
}

#[cfg(windows)]
fn os_user() -> Option<String> {
    std::env::var("USERNAME")
        .ok()
        .map(|name| name.trim().to_lowercase())
}

#[cfg(not(any(unix, windows)))]
fn os_user() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
mod platform {
    pub(super) fn raw_machine_id() -> Option<String> {
        ["/etc/machine-id", "/var/lib/dbus/machine-id"]
            .iter()
            .find_map(|path| {
                std::fs::read_to_string(path)
                    .ok()
                    .as_deref()
                    .and_then(super::normalize_raw_id)
            })
    }

    pub(super) fn in_container() -> bool {
        let env = |name: &str| std::env::var(name).ok();
        let exists = |path: &str| std::path::Path::new(path).exists();
        super::linux_container(&env, &exists)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    pub(super) fn raw_machine_id() -> Option<String> {
        let output = std::process::Command::new("/usr/sbin/ioreg")
            .args(["-rd1", "-c", "IOPlatformExpertDevice"])
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        super::parse_ioreg_platform_uuid(&String::from_utf8_lossy(&output.stdout))
    }

    pub(super) fn in_container() -> bool {
        false
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    };

    pub(super) fn raw_machine_id() -> Option<String> {
        let wide = |text: &str| {
            text.encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        let subkey = wide(r"SOFTWARE\Microsoft\Cryptography");
        let value = wide("MachineGuid");
        let mut buffer = [0u16; 128];
        let mut bytes = u32::try_from(std::mem::size_of_val(&buffer)).ok()?;
        // SAFETY: both names are NUL-terminated UTF-16 that outlive the call, `buffer` is
        // writable for `bytes` bytes, and a null type pointer is allowed. RRF_RT_REG_SZ makes
        // the API NUL-terminate the string or fail with ERROR_MORE_DATA.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let len = buffer.iter().position(|&unit| unit == 0)?;
        String::from_utf16(&buffer[..len]).ok()
    }

    pub(super) fn in_container() -> bool {
        false
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod platform {
    pub(super) fn raw_machine_id() -> Option<String> {
        None
    }

    pub(super) fn in_container() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const ORIGIN: &str = "https://relay.example.com";

    fn key_with(
        env: &dyn Fn(&str) -> Option<String>,
        in_container: bool,
        raw_id: Option<&str>,
        user: Option<&str>,
    ) -> Option<String> {
        let raw_id = raw_id.map(str::to_string);
        let user = user.map(str::to_string);
        device_key_from(
            ORIGIN,
            &Sources {
                env,
                in_container: &|| in_container,
                raw_id: &|| raw_id.clone(),
                user: &|| user.clone(),
            },
        )
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn is_lower_hex_64(key: &str) -> bool {
        key.len() == 64
            && key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn derive_is_pinned_so_keys_survive_upgrades() {
        // Given the documented preimage layout; the server compares keys across releases.
        // When/Then: the digest matches an externally computed SHA-256.
        assert_eq!(
            derive(ORIGIN, "abc123", "501"),
            "38e242ddab45123b78c6c9c4e2249fa45f5b06c6bf0bc7bd293b64b82e5d8d3f"
        );
    }

    #[test]
    fn derive_changes_with_each_input() {
        let base = derive(ORIGIN, "abc123", "501");
        assert_eq!(base, derive(ORIGIN, "abc123", "501"));
        assert!(is_lower_hex_64(&base));
        assert_ne!(base, derive("https://other.example.com", "abc123", "501"));
        assert_ne!(base, derive(ORIGIN, "abc124", "501"));
        assert_ne!(base, derive(ORIGIN, "abc123", "502"));
    }

    #[test]
    fn device_key_is_stable_and_normalizes_origin_and_id() {
        let first = key_with(&no_env, false, Some("abc123"), Some("501"));
        assert_eq!(
            first.as_deref(),
            Some(derive(ORIGIN, "abc123", "501").as_str())
        );
        assert_eq!(
            first,
            key_with(&no_env, false, Some(" ABC123\n"), Some("501"))
        );
        let slash = device_key_from(
            "https://relay.example.com/",
            &Sources {
                env: &no_env,
                in_container: &|| false,
                raw_id: &|| Some("abc123".into()),
                user: &|| Some("501".into()),
            },
        );
        assert_eq!(first, slash);
    }

    #[test]
    fn opt_out_env_yields_none_without_reading_the_machine_id() {
        let reads = Cell::new(0);
        let env = |name: &str| (name == OPT_OUT_ENV).then(|| "0".to_string());
        let key = device_key_from(
            ORIGIN,
            &Sources {
                env: &env,
                in_container: &|| false,
                raw_id: &|| {
                    reads.set(reads.get() + 1);
                    Some("abc123".into())
                },
                user: &|| Some("501".into()),
            },
        );
        assert_eq!(key, None);
        assert_eq!(reads.get(), 0);
    }

    #[test]
    fn opt_out_env_other_than_zero_keeps_the_key() {
        let env = |name: &str| (name == OPT_OUT_ENV).then(|| "1".to_string());
        assert!(key_with(&env, false, Some("abc123"), Some("501")).is_some());
    }

    #[test]
    fn container_yields_none() {
        assert_eq!(key_with(&no_env, true, Some("abc123"), Some("501")), None);
    }

    #[test]
    fn placeholder_or_missing_ids_yield_none() {
        for raw in [
            "",
            "  \n",
            "uninitialized",
            "UNINITIALIZED\n",
            "00000000000000000000000000000000",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert_eq!(
                key_with(&no_env, false, Some(raw), Some("501")),
                None,
                "{raw:?}"
            );
        }
        assert_eq!(key_with(&no_env, false, None, Some("501")), None);
    }

    #[test]
    fn missing_or_empty_user_yields_none() {
        assert_eq!(key_with(&no_env, false, Some("abc123"), Some("")), None);
        assert_eq!(key_with(&no_env, false, Some("abc123"), None), None);
    }

    #[test]
    fn linux_container_detects_markers_and_env() {
        let none = |_: &str| false;
        let env_set = |name: &str| (name == "container").then(|| "podman".to_string());
        let env_empty = |name: &str| (name == "container").then(String::new);
        assert!(!linux_container(&no_env, &none));
        assert!(linux_container(&env_set, &none));
        assert!(!linux_container(&env_empty, &none));
        let dockerenv = |path: &str| path == "/.dockerenv";
        let containerenv = |path: &str| path == "/run/.containerenv";
        assert!(linux_container(&no_env, &dockerenv));
        assert!(linux_container(&no_env, &containerenv));
    }

    #[test]
    fn ioreg_platform_uuid_is_parsed() {
        let text = "+-o J316sAP  <class IOPlatformExpertDevice>\n    {\n      \"IOPlatformSerialNumber\" = \"X\"\n      \"IOPlatformUUID\" = \"1A2B3C4D-0000-4000-8000-ABCDEF012345\"\n    }\n";
        assert_eq!(
            parse_ioreg_platform_uuid(text).as_deref(),
            Some("1A2B3C4D-0000-4000-8000-ABCDEF012345")
        );
        let serial_only = "\"IOPlatformSerialNumber\" = \"X\"";
        assert_eq!(parse_ioreg_platform_uuid(serial_only), None);
    }
}
