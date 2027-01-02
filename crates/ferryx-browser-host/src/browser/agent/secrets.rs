//! Process-wide RAM-only zeroized secret store for unseen agent secret injection.
//!
//! Secrets stored here live strictly in heap memory inside `zeroize::Zeroizing<String>`, expire
//! automatically after [`SECRET_TTL`] (30 minutes), are scoped per controller, and are capped at
//! [`MAX_SECRET_ENTRIES`] live entries. Listing returns names and remaining TTL only — secret
//! values are never returned, logged, or formatted in `Debug` output.

use std::collections::HashMap;
use std::fmt;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Lifetime of each RAM-only secret before automatic expiry (30 minutes).
pub const SECRET_TTL: Duration = Duration::from_secs(30 * 60);

/// Maximum live entries held in the secret store at once.
pub const MAX_SECRET_ENTRIES: usize = 64;

/// Maximum byte length of a single secret value (64 KiB).
pub const MAX_SECRET_BYTES: usize = 64 * 1024;

/// Maximum character length of a secret name.
pub const MAX_SECRET_NAME_LEN: usize = 64;

/// Secret-free metadata returned by `browser.secret.set` and `browser.secret.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretMetadata {
    pub name: String,
    pub expires_in_secs: u64,
}

struct SecretEntry {
    value: Zeroizing<String>,
    expires_at: Instant,
}

impl fmt::Debug for SecretEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretEntry")
            .field("value", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Validates a secret name (`1..=64` ASCII `[A-Za-z0-9._-]`).
pub fn validate_secret_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SECRET_NAME_LEN {
        return Err(format!(
            "secret name must be 1 to {MAX_SECRET_NAME_LEN} characters"
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(
            "secret name may contain only ASCII letters, digits, `.`, `_`, and `-`".to_string(),
        );
    }
    Ok(trimmed.to_string())
}

/// Defense-in-depth scrubbing: removes any accidental occurrence of `secret` (raw or
/// JSON-string-escaped) from an error or diagnostic string before it leaves the host.
pub fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    let mut out = if text.contains(secret) {
        text.replace(secret, "[redacted]")
    } else {
        text.to_string()
    };
    if let Ok(json_quoted) = serde_json::to_string(secret) {
        let json_quoted = Zeroizing::new(json_quoted);
        let escaped = json_quoted
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(json_quoted.as_str());
        if !escaped.is_empty() && escaped != secret && out.contains(escaped) {
            out = out.replace(escaped, "[redacted]");
        }
    }
    out
}

/// Scrubs any raw or JSON-escaped occurrence of `secret` from every [`crate::browser::BrowserError`]
/// variant that carries a string message.
#[allow(dead_code)]
pub(crate) fn scrub_browser_error(
    error: crate::browser::BrowserError,
    secret: &str,
) -> crate::browser::BrowserError {
    use crate::browser::BrowserError as E;
    match error {
        E::NotFound(msg) => E::NotFound(scrub_secret(&msg, secret)),
        E::WebviewNotFound(msg) => E::WebviewNotFound(scrub_secret(&msg, secret)),
        E::InvalidUrl(msg) => E::InvalidUrl(scrub_secret(&msg, secret)),
        E::SchemeDenied(msg) => E::SchemeDenied(scrub_secret(&msg, secret)),
        E::UnsupportedProfile(msg) => E::UnsupportedProfile(scrub_secret(&msg, secret)),
        E::CreateFailed(msg) => E::CreateFailed(scrub_secret(&msg, secret)),
        E::NavigationFailed(msg) => E::NavigationFailed(scrub_secret(&msg, secret)),
        E::HistoryFailed(msg) => E::HistoryFailed(scrub_secret(&msg, secret)),
        E::FindFailed(msg) => E::FindFailed(scrub_secret(&msg, secret)),
        E::DownloadFailed(msg) => E::DownloadFailed(scrub_secret(&msg, secret)),
        E::CookieImport(msg) => E::CookieImport(scrub_secret(&msg, secret)),
        E::CloseFailed(msg) => E::CloseFailed(scrub_secret(&msg, secret)),
        E::PlatformUnsupported(msg) => E::PlatformUnsupported(scrub_secret(&msg, secret)),
        E::AutomationTargetNotFound(msg) => {
            E::AutomationTargetNotFound(scrub_secret(&msg, secret))
        }
        E::AutomationFailed(msg) => E::AutomationFailed(scrub_secret(&msg, secret)),
        E::CliUnavailable(msg) => E::CliUnavailable(scrub_secret(&msg, secret)),
        E::DialogBlocking { kind, message } => E::DialogBlocking {
            kind: scrub_secret(&kind, secret),
            message: scrub_secret(&message, secret),
        },
        E::Internal(msg) => E::Internal(scrub_secret(&msg, secret)),
        other @ (E::InvalidBounds
        | E::DownloadCancelled
        | E::AutomationUnsupported(_)
        | E::AutomationSnapshotStale
        | E::Authority(_)) => other,
    }
}

/// Process-wide RAM-only zeroized secret store.
#[derive(Default)]
pub struct SecretStore {
    entries: Mutex<HashMap<(String, String), SecretEntry>>,
}

impl fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.lock().len();
        f.debug_struct("SecretStore")
            .field("entry_count", &count)
            .finish()
    }
}

impl SecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_locked(map: &mut HashMap<(String, String), SecretEntry>, now: Instant) {
        map.retain(|_, entry| entry.expires_at > now);
    }

    /// Stores (or replaces) a secret for `controller` under `name`, expiring in [`SECRET_TTL`].
    pub fn set(
        &self,
        controller: &str,
        name: &str,
        value: Zeroizing<String>,
    ) -> Result<SecretMetadata, String> {
        self.set_at(controller, name, value, Instant::now())
    }

    pub fn set_at(
        &self,
        controller: &str,
        name: &str,
        value: Zeroizing<String>,
        now: Instant,
    ) -> Result<SecretMetadata, String> {
        let name = validate_secret_name(name)?;
        if value.is_empty() {
            return Err("secret value cannot be empty".to_string());
        }
        if value.len() > MAX_SECRET_BYTES {
            return Err(format!(
                "secret value exceeds maximum of {MAX_SECRET_BYTES} bytes"
            ));
        }
        let key = (controller.to_string(), name.clone());
        let mut map = self.entries.lock();
        Self::prune_locked(&mut map, now);
        if !map.contains_key(&key) && map.len() >= MAX_SECRET_ENTRIES {
            return Err(format!(
                "secret store is full (max {MAX_SECRET_ENTRIES} entries); clear unused secrets first"
            ));
        }
        let expires_at = now + SECRET_TTL;
        map.insert(key, SecretEntry { value, expires_at });
        Ok(SecretMetadata {
            name,
            expires_in_secs: SECRET_TTL.as_secs(),
        })
    }

    /// Lists live secret names and remaining TTLs for `controller` (NEVER values).
    pub fn list(&self, controller: &str) -> Vec<SecretMetadata> {
        self.list_at(controller, Instant::now())
    }

    pub fn list_at(&self, controller: &str, now: Instant) -> Vec<SecretMetadata> {
        let mut map = self.entries.lock();
        Self::prune_locked(&mut map, now);
        let mut out: Vec<SecretMetadata> = map
            .iter()
            .filter(|((owner, _), _)| owner == controller)
            .map(|((_, name), entry)| SecretMetadata {
                name: name.clone(),
                expires_in_secs: entry.expires_at.saturating_duration_since(now).as_secs(),
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Clears one named secret (when `name` is `Some`) or every secret belonging to `controller`.
    /// Returns the number of entries removed and zeroized.
    pub fn clear(&self, controller: &str, name: Option<&str>) -> usize {
        self.clear_at(controller, name, Instant::now())
    }

    pub fn clear_at(&self, controller: &str, name: Option<&str>, now: Instant) -> usize {
        let mut map = self.entries.lock();
        Self::prune_locked(&mut map, now);
        match name {
            Some(target) => usize::from(
                map.remove(&(controller.to_string(), target.trim().to_string()))
                    .is_some(),
            ),
            None => {
                let before = map.len();
                map.retain(|(owner, _), _| owner != controller);
                before - map.len()
            }
        }
    }

    /// Resolves a live secret value for `controller` and `name` inside a `Zeroizing<String>`.
    pub fn resolve(&self, controller: &str, name: &str) -> Option<Zeroizing<String>> {
        self.resolve_at(controller, name, Instant::now())
    }

    pub fn resolve_at(
        &self,
        controller: &str,
        name: &str,
        now: Instant,
    ) -> Option<Zeroizing<String>> {
        let mut map = self.entries.lock();
        Self::prune_locked(&mut map, now);
        map.get(&(controller.to_string(), name.trim().to_string()))
            .map(|entry| entry.value.clone())
    }
}

/// Process-wide RAM-only secret store shared by desktop and headless browser agent hosts.
pub static SECRET_STORE: LazyLock<SecretStore> = LazyLock::new(SecretStore::new);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_list_resolve_clear_and_ttl_expiry() {
        let store = SecretStore::new();
        let start = Instant::now();

        let meta = store
            .set_at(
                "ctrl-a",
                "api_token",
                Zeroizing::new("super-secret-value".into()),
                start,
            )
            .expect("set succeeds");
        assert_eq!(meta.name, "api_token");
        assert_eq!(meta.expires_in_secs, SECRET_TTL.as_secs());

        // List returns metadata only; serialized JSON never carries the secret.
        let listed = store.list_at("ctrl-a", start + Duration::from_secs(60));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "api_token");
        assert_eq!(listed[0].expires_in_secs, SECRET_TTL.as_secs() - 60);
        assert!(!serde_json::to_string(&listed)
            .unwrap()
            .contains("super-secret-value"));

        // Controller isolation: another controller cannot see or resolve ctrl-a's secret.
        assert!(store.list_at("ctrl-b", start).is_empty());
        assert!(store.resolve_at("ctrl-b", "api_token", start).is_none());

        // Resolve works before expiry and fails once TTL elapses.
        assert_eq!(
            store
                .resolve_at("ctrl-a", "api_token", start + Duration::from_secs(10))
                .as_deref()
                .map(String::as_str),
            Some("super-secret-value")
        );
        assert!(store
            .resolve_at("ctrl-a", "api_token", start + SECRET_TTL)
            .is_none());

        // Re-set and clear single vs all.
        store
            .set_at("ctrl-a", "s1", Zeroizing::new("v1".into()), start)
            .unwrap();
        store
            .set_at("ctrl-a", "s2", Zeroizing::new("v2".into()), start)
            .unwrap();
        assert_eq!(store.clear_at("ctrl-a", Some("s1"), start), 1);
        assert_eq!(store.clear_at("ctrl-a", Some("s1"), start), 0);
        assert_eq!(store.list_at("ctrl-a", start).len(), 1);
        assert_eq!(store.clear_at("ctrl-a", None, start), 1);
        assert!(store.list_at("ctrl-a", start).is_empty());
    }

    #[test]
    fn enforces_max_entries_and_updates_in_place() {
        let store = SecretStore::new();
        let now = Instant::now();
        for i in 0..MAX_SECRET_ENTRIES {
            store
                .set_at("ctrl", &format!("k{i}"), Zeroizing::new("val".into()), now)
                .expect("within cap");
        }
        // Updating an existing entry stays allowed at the cap.
        store
            .set_at("ctrl", "k0", Zeroizing::new("updated".into()), now)
            .expect("overwrite allowed");
        assert_eq!(
            store
                .resolve_at("ctrl", "k0", now)
                .as_deref()
                .map(String::as_str),
            Some("updated")
        );
        // Adding a 65th distinct entry is refused.
        let err = store
            .set_at("ctrl", "overflow", Zeroizing::new("v".into()), now)
            .expect_err("cap enforced");
        assert!(err.contains("full"));
    }

    #[test]
    fn debug_and_scrub_never_leak_secret_values() {
        let entry = SecretEntry {
            value: Zeroizing::new("top-secret-password".into()),
            expires_at: Instant::now() + SECRET_TTL,
        };
        let dbg = format!("{entry:?}");
        assert!(!dbg.contains("top-secret-password"));
        assert!(dbg.contains("[redacted]"));
        assert_eq!(
            scrub_secret("failed while writing top-secret-password!", "top-secret-password"),
            "failed while writing [redacted]!"
        );
        // JSON-escaped form (quotes, backslashes, newlines) must also be scrubbed.
        let special = "p\"w\\line1\nline2";
        let leaked_escaped = format!(r#"SyntaxError near "p\"w\\line1\nline2" in script"#);
        let scrubbed = scrub_secret(&leaked_escaped, special);
        assert!(!scrubbed.contains(r#"p\"w\\line1\nline2"#), "{scrubbed}");
        assert!(scrubbed.contains("[redacted]"), "{scrubbed}");

        let err = scrub_browser_error(
            crate::browser::BrowserError::AutomationTargetNotFound(format!(
                "missing node for {leaked_escaped}"
            )),
            special,
        );
        assert!(!err.to_string().contains(r#"p\"w\\line1\nline2"#));
        let dlg = scrub_browser_error(
            crate::browser::BrowserError::DialogBlocking {
                kind: "alert".into(),
                message: format!("echo {special}"),
            },
            special,
        );
        assert!(!dlg.to_string().contains(special));
    }

    #[test]
    fn invalid_names_and_empty_values_are_refused() {
        let store = SecretStore::new();
        let now = Instant::now();
        for bad in ["", "   ", "has space", "../escape", "a/b"] {
            assert!(store
                .set_at("ctrl", bad, Zeroizing::new("v".into()), now)
                .is_err());
        }
        assert!(store
            .set_at("ctrl", "ok", Zeroizing::new(String::new()), now)
            .is_err());
    }
}
