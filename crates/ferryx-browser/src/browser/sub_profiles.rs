//! Ephemeral browser sub-profiles for isolated in-memory cookie/storage partitions.
//!
//! A sub-profile belongs to a parent browser profile (sharing its bookmarks, vault, and settings)
//! while receiving a deterministic safe partition token (`subprofile:<parent>:<slug>`) so the CEF
//! engine creates an isolated in-memory `CefRequestContext` cookie jar per sub-profile.
//! Sub-profiles expire automatically after 1 hour of inactivity and are capped at 16 per parent
//! profile.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Maximum active ephemeral sub-profiles allowed per parent browser profile.
pub const MAX_SUB_PROFILES_PER_PROFILE: usize = 16;
/// Idle time-to-live before a sub-profile is eligible for pruning (1 hour).
pub const SUB_PROFILE_IDLE_TTL: Duration = Duration::from_secs(60 * 60);
/// Maximum length of a sanitized slug segment in the partition token.
const MAX_SLUG_LEN: usize = 48;
/// Maximum byte length of a sub-profile note.
const MAX_NOTE_LEN: usize = 2048;

/// Prefix of every sub-profile partition token.
pub const SUB_PROFILE_TOKEN_PREFIX: &str = "subprofile:";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubProfileError {
    #[error("invalid parent profile name")]
    InvalidParentProfile,
    #[error("invalid sub-profile name")]
    InvalidName,
    #[error("sub-profile limit ({max}) reached for profile {parent_profile}")]
    LimitReached { parent_profile: String, max: usize },
    #[error("sub-profile '{name}' was not found in profile '{parent_profile}'")]
    NotFound {
        parent_profile: String,
        name: String,
    },
    #[error("sub-profile note exceeds maximum length ({max} bytes)")]
    NoteTooLong { max: usize },
}

/// Public snapshot of an active ephemeral sub-profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubProfile {
    /// Deterministic CEF partition token (`subprofile:<parent>:<slug>`).
    pub id: String,
    pub parent_profile: String,
    pub name: String,
    pub slug: String,
    pub note: Option<String>,
    pub created_at_ms: i64,
    pub last_used_at_ms: i64,
}

#[derive(Debug, Clone)]
struct Entry {
    info: SubProfile,
    last_used: Instant,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// Sanitizes an arbitrary label into a lowercase ASCII `[a-z0-9-]` slug.
pub fn sanitize_slug(raw: &str) -> Option<String> {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            last_dash = false;
        } else if !slug.is_empty() && !last_dash {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= MAX_SLUG_LEN {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        None
    } else {
        Some(slug)
    }
}

/// Builds a deterministic safe partition token `subprofile:<parent_slug>:<name_slug>`.
pub fn partition_token(parent_profile: &str, name: &str) -> Result<(String, String, String), SubProfileError> {
    let parent_slug =
        sanitize_slug(parent_profile).ok_or(SubProfileError::InvalidParentProfile)?;
    if parent_slug == "private" {
        return Err(SubProfileError::InvalidParentProfile);
    }
    let name_slug = sanitize_slug(name).ok_or(SubProfileError::InvalidName)?;
    let token = format!("{SUB_PROFILE_TOKEN_PREFIX}{parent_slug}:{name_slug}");
    Ok((token, parent_slug, name_slug))
}

/// Validates a wire-safe sub-profile partition token (`subprofile:<parent>:<slug>`).
pub fn is_valid_partition_token(token: &str) -> bool {
    if token.len() > 128 {
        return false;
    }
    let Some(rest) = token.strip_prefix(SUB_PROFILE_TOKEN_PREFIX) else {
        return false;
    };
    let Some((parent, slug)) = rest.split_once(':') else {
        return false;
    };
    if parent.is_empty() || parent == "private" || slug.is_empty() || slug.contains(':') {
        return false;
    }
    let valid_segment = |seg: &str| {
        !seg.starts_with('-')
            && !seg.ends_with('-')
            && seg
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    valid_segment(parent) && valid_segment(slug)
}

/// Thread-safe registry of ephemeral sub-profiles across all parent browser profiles.
pub struct SubProfileManager {
    entries: Mutex<HashMap<String, Entry>>,
    ttl: Duration,
    max_per_profile: usize,
}

impl Default for SubProfileManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SubProfileManager {
    pub fn new() -> Self {
        Self::with_limits(SUB_PROFILE_IDLE_TTL, MAX_SUB_PROFILES_PER_PROFILE)
    }

    pub fn with_limits(ttl: Duration, max_per_profile: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl,
            max_per_profile,
        }
    }

    /// Creates or reuses (deduplicates by slug) an ephemeral sub-profile under `parent_profile`.
    pub fn create(&self, parent_profile: &str, name: &str) -> Result<SubProfile, SubProfileError> {
        self.create_at(parent_profile, name, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::create`].
    pub fn create_at(
        &self,
        parent_profile: &str,
        name: &str,
        now: Instant,
    ) -> Result<SubProfile, SubProfileError> {
        let (id, parent_slug, slug) = partition_token(parent_profile, name)?;
        let display_name = name.trim().to_string();
        let mut entries = self.entries.lock();
        Self::prune_locked(&mut entries, now, self.ttl);

        if let Some(existing) = entries.get_mut(&id) {
            existing.last_used = now;
            existing.info.last_used_at_ms = now_ms();
            return Ok(existing.info.clone());
        }

        let count_for_parent = entries
            .values()
            .filter(|entry| entry.info.parent_profile == parent_slug)
            .count();
        if count_for_parent >= self.max_per_profile {
            return Err(SubProfileError::LimitReached {
                parent_profile: parent_slug,
                max: self.max_per_profile,
            });
        }

        let ts = now_ms();
        let info = SubProfile {
            id: id.clone(),
            parent_profile: parent_slug,
            name: display_name,
            slug,
            note: None,
            created_at_ms: ts,
            last_used_at_ms: ts,
        };
        entries.insert(
            id,
            Entry {
                info: info.clone(),
                last_used: now,
            },
        );
        Ok(info)
    }

    /// Lists all active sub-profiles for `parent_profile`, oldest first (then by slug).
    pub fn list(&self, parent_profile: &str) -> Vec<SubProfile> {
        self.list_at(parent_profile, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::list`].
    pub fn list_at(&self, parent_profile: &str, now: Instant) -> Vec<SubProfile> {
        let Some(parent_slug) = sanitize_slug(parent_profile).filter(|s| s != "private") else {
            return Vec::new();
        };
        let mut entries = self.entries.lock();
        Self::prune_locked(&mut entries, now, self.ttl);
        let mut result: Vec<SubProfile> = entries
            .values()
            .filter(|entry| entry.info.parent_profile == parent_slug)
            .map(|entry| entry.info.clone())
            .collect();
        result.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.slug.cmp(&b.slug))
        });
        result
    }

    /// Looks up a sub-profile by its partition token `id`.
    pub fn get(&self, id: &str) -> Option<SubProfile> {
        let mut entries = self.entries.lock();
        Self::prune_locked(&mut entries, Instant::now(), self.ttl);
        entries.get(id).map(|entry| entry.info.clone())
    }

    /// Sets or clears (when `text` is empty/whitespace) a human-readable note on a sub-profile.
    pub fn note(
        &self,
        parent_profile: &str,
        name: &str,
        text: &str,
    ) -> Result<SubProfile, SubProfileError> {
        self.note_at(parent_profile, name, text, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::note`].
    pub fn note_at(
        &self,
        parent_profile: &str,
        name: &str,
        text: &str,
        now: Instant,
    ) -> Result<SubProfile, SubProfileError> {
        let (id, parent_slug, _) = partition_token(parent_profile, name)?;
        let trimmed = text.trim();
        if trimmed.len() > MAX_NOTE_LEN {
            return Err(SubProfileError::NoteTooLong { max: MAX_NOTE_LEN });
        }
        let mut entries = self.entries.lock();
        Self::prune_locked(&mut entries, now, self.ttl);
        let entry = entries.get_mut(&id).ok_or_else(|| SubProfileError::NotFound {
            parent_profile: parent_slug,
            name: name.trim().to_string(),
        })?;
        entry.info.note = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
        entry.last_used = now;
        entry.info.last_used_at_ms = now_ms();
        Ok(entry.info.clone())
    }

    /// Removes a sub-profile by `(parent_profile, name)` and returns it.
    pub fn remove(&self, parent_profile: &str, name: &str) -> Result<SubProfile, SubProfileError> {
        let (id, parent_slug, _) = partition_token(parent_profile, name)?;
        let mut entries = self.entries.lock();
        entries
            .remove(&id)
            .map(|entry| entry.info)
            .ok_or_else(|| SubProfileError::NotFound {
                parent_profile: parent_slug,
                name: name.trim().to_string(),
            })
    }

    /// Removes a sub-profile directly by its partition token `id`.
    pub fn remove_by_id(&self, id: &str) -> Option<SubProfile> {
        self.entries.lock().remove(id).map(|entry| entry.info)
    }

    /// Refreshes the idle TTL timestamp of sub-profile `id`. Returns `true` if found.
    pub fn touch(&self, id: &str) -> bool {
        self.touch_at(id, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::touch`].
    pub fn touch_at(&self, id: &str, now: Instant) -> bool {
        let mut entries = self.entries.lock();
        if let Some(entry) = entries.get_mut(id) {
            if now.saturating_duration_since(entry.last_used) >= self.ttl {
                entries.remove(id);
                return false;
            }
            entry.last_used = now;
            entry.info.last_used_at_ms = now_ms();
            true
        } else {
            false
        }
    }

    /// Removes all sub-profiles whose idle time has reached or exceeded the TTL, returning their
    /// removed partition token IDs.
    pub fn prune_expired(&self, now: Instant) -> Vec<String> {
        let mut entries = self.entries.lock();
        Self::prune_locked(&mut entries, now, self.ttl)
    }

    fn prune_locked(entries: &mut HashMap<String, Entry>, now: Instant, ttl: Duration) -> Vec<String> {
        let expired: Vec<String> = entries
            .iter()
            .filter(|(_, entry)| now.saturating_duration_since(entry.last_used) >= ttl)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            entries.remove(id);
        }
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_dedup_note_and_remove_work_with_deterministic_tokens() {
        let mgr = SubProfileManager::new();
        let now = Instant::now();

        let sp = mgr.create_at("Default", "Staging QA #1", now).unwrap();
        assert_eq!(sp.id, "subprofile:default:staging-qa-1");
        assert_eq!(sp.parent_profile, "default");
        assert_eq!(sp.slug, "staging-qa-1");
        assert_eq!(sp.note, None);
        assert!(is_valid_partition_token(&sp.id));

        // Dedup: same slug with different spacing/casing returns the existing sub-profile.
        let dup = mgr
            .create_at("default", "  staging   qa 1 ", now + Duration::from_secs(5))
            .unwrap();
        assert_eq!(dup.id, sp.id);
        assert_eq!(mgr.list_at("default", now + Duration::from_secs(5)).len(), 1);

        // Note set and clear.
        let noted = mgr
            .note_at("default", "staging-qa-1", "Testing OAuth flow", now + Duration::from_secs(10))
            .unwrap();
        assert_eq!(noted.note.as_deref(), Some("Testing OAuth flow"));
        let cleared = mgr
            .note_at("default", "staging-qa-1", "   ", now + Duration::from_secs(15))
            .unwrap();
        assert_eq!(cleared.note, None);

        // Remove.
        let removed = mgr.remove("default", "staging-qa-1").unwrap();
        assert_eq!(removed.id, sp.id);
        assert!(mgr.list_at("default", now + Duration::from_secs(20)).is_empty());
        assert!(matches!(
            mgr.remove("default", "staging-qa-1"),
            Err(SubProfileError::NotFound { .. })
        ));
    }

    #[test]
    fn ttl_expiry_and_touch_extension_work() {
        let mgr = SubProfileManager::new();
        let t0 = Instant::now();

        let a = mgr.create_at("work", "alpha", t0).unwrap();
        let b = mgr.create_at("work", "beta", t0).unwrap();

        // Touch `b` at 30 minutes; `a` stays untouched.
        assert!(mgr.touch_at(&b.id, t0 + Duration::from_secs(30 * 60)));

        // At 60 minutes, `a` expires while `b` remains active.
        let pruned = mgr.prune_expired(t0 + SUB_PROFILE_IDLE_TTL);
        assert_eq!(pruned, vec![a.id.clone()]);
        let remaining = mgr.list_at("work", t0 + SUB_PROFILE_IDLE_TTL);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, b.id);

        // At 90 minutes, `b` also expires.
        let pruned2 = mgr.prune_expired(t0 + Duration::from_secs(90 * 60));
        assert_eq!(pruned2, vec![b.id]);
        assert!(mgr.list_at("work", t0 + Duration::from_secs(90 * 60)).is_empty());
    }

    #[test]
    fn enforces_max_sixteen_per_parent_profile_independently() {
        let mgr = SubProfileManager::new();
        let now = Instant::now();

        for i in 0..MAX_SUB_PROFILES_PER_PROFILE {
            mgr.create_at("default", &format!("session-{i}"), now)
                .unwrap();
        }
        // 17th fails with LimitReached.
        assert!(matches!(
            mgr.create_at("default", "session-overflow", now),
            Err(SubProfileError::LimitReached {
                max: MAX_SUB_PROFILES_PER_PROFILE,
                ..
            })
        ));
        // Another parent profile has its own 16-slot budget.
        assert!(mgr.create_at("personal", "session-0", now).is_ok());

        // After TTL passes, expired slots free up automatically on next create.
        let after_ttl = now + SUB_PROFILE_IDLE_TTL;
        assert!(mgr.create_at("default", "fresh-session", after_ttl).is_ok());
        assert_eq!(mgr.list_at("default", after_ttl).len(), 1);
    }

    #[test]
    fn rejects_invalid_names_and_malformed_partition_tokens() {
        let mgr = SubProfileManager::new();
        assert!(matches!(
            mgr.create("default", "!!!"),
            Err(SubProfileError::InvalidName)
        ));
        assert!(matches!(
            mgr.create("   ", "valid"),
            Err(SubProfileError::InvalidParentProfile)
        ));
        for private_parent in ["private", "Private", "PRIVATE", " private "] {
            assert!(matches!(
                mgr.create(private_parent, "valid"),
                Err(SubProfileError::InvalidParentProfile)
            ));
        }
        assert!(!is_valid_partition_token(""));
        assert!(!is_valid_partition_token("subprofile:private:work-1"));
        assert!(!is_valid_partition_token("default:work"));
        assert!(!is_valid_partition_token("subprofile:default"));
        assert!(!is_valid_partition_token("subprofile:default:a:b"));
        assert!(!is_valid_partition_token("subprofile:DEFAULT:work"));
        assert!(!is_valid_partition_token("subprofile:default:has space"));
        assert!(is_valid_partition_token("subprofile:default:work-1"));
    }
}
