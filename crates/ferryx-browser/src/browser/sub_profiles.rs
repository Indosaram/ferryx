//! Ephemeral browser sub-profiles for isolated in-memory cookie/storage partitions.
//!
//! A sub-profile belongs to a parent browser profile (sharing its bookmarks, vault, and settings)
//! while receiving a per-instance nonced partition token (`subprofile:<parent>:<slug>:<nonce8>`)
//! so the CEF engine creates an isolated in-memory `CefRequestContext` cookie jar per sub-profile
//! and recreating a deleted sub-profile never reattaches to an old live context.
//! Sub-profiles expire automatically after 1 hour of inactivity and are capped at 16 per parent
//! profile.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Maximum active ephemeral sub-profiles allowed per parent browser profile.
pub const MAX_SUB_PROFILES_PER_PROFILE: usize = 16;
/// Idle time-to-live before a sub-profile is eligible for pruning (1 hour).
pub const SUB_PROFILE_IDLE_TTL: Duration = Duration::from_secs(60 * 60);
/// Maximum length of a sanitized slug segment in the partition token.
const MAX_SLUG_LEN: usize = 48;
/// Maximum length of a parent profile identifier.
const MAX_PARENT_PROFILE_LEN: usize = 64;
/// Length in lowercase hex characters of the per-instance partition nonce.
const PARTITION_NONCE_LEN: usize = 8;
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
    /// Nonced CEF partition token (`subprofile:<parent_slug>:<slug>:<nonce8>`).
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

#[derive(Default)]
struct Registry {
    /// Active sub-profiles keyed by unique nonced partition token.
    by_id: HashMap<String, Entry>,
    /// Index from `(canonical_parent_profile, slug)` to active partition token.
    by_name: HashMap<(String, String), String>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// Validates and canonicalizes a parent browser profile identifier while preserving exact
/// named IDs (`.`, `_`, `-`, and mixed case such as `"work_qa"` or `"alice.corp"`).
///
/// Matches `BrowserProfileId::from_id`: `"default"` canonicalizes to `"default"`, `"private"`
/// (case-insensitive, or anything whose slug is `"private"`) is rejected, and empty, control,
/// path-traversal, or malformed identifiers are rejected.
pub fn canonical_parent_profile(raw: &str) -> Result<String, SubProfileError> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_PARENT_PROFILE_LEN
        || !bytes[0].is_ascii_alphanumeric()
        || trimmed.contains("..")
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-'))
    {
        return Err(SubProfileError::InvalidParentProfile);
    }
    if trimmed.eq_ignore_ascii_case("private") {
        return Err(SubProfileError::InvalidParentProfile);
    }
    if sanitize_slug(trimmed).as_deref() == Some("private") {
        return Err(SubProfileError::InvalidParentProfile);
    }
    if trimmed.eq_ignore_ascii_case("default") {
        Ok("default".to_string())
    } else {
        Ok(trimmed.to_string())
    }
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

fn generate_partition_nonce() -> String {
    let bytes = *Uuid::new_v4().as_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

fn validate_note(note: Option<&str>) -> Result<Option<String>, SubProfileError> {
    let Some(raw) = note else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.len() > MAX_NOTE_LEN {
        return Err(SubProfileError::NoteTooLong { max: MAX_NOTE_LEN });
    }
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

/// Builds a fresh nonced safe partition token `subprofile:<parent_slug>:<name_slug>:<nonce8>`.
pub fn partition_token(
    parent_profile: &str,
    name: &str,
) -> Result<(String, String, String), SubProfileError> {
    let canonical_parent = canonical_parent_profile(parent_profile)?;
    let parent_slug =
        sanitize_slug(&canonical_parent).ok_or(SubProfileError::InvalidParentProfile)?;
    if parent_slug == "private" {
        return Err(SubProfileError::InvalidParentProfile);
    }
    let name_slug = sanitize_slug(name).ok_or(SubProfileError::InvalidName)?;
    let nonce = generate_partition_nonce();
    let token = format!("{SUB_PROFILE_TOKEN_PREFIX}{parent_slug}:{name_slug}:{nonce}");
    Ok((token, parent_slug, name_slug))
}

/// Validates a wire-safe sub-profile partition token (`subprofile:<parent>:<slug>` or
/// `subprofile:<parent>:<slug>:<nonce8>`), rejecting `"private"` parents and malformed segments.
pub fn is_valid_partition_token(token: &str) -> bool {
    if token.len() > 128 {
        return false;
    }
    let Some(rest) = token.strip_prefix(SUB_PROFILE_TOKEN_PREFIX) else {
        return false;
    };
    let mut parts = rest.split(':');
    let (Some(parent), Some(slug)) = (parts.next(), parts.next()) else {
        return false;
    };
    let nonce = parts.next();
    if parts.next().is_some() {
        return false;
    }
    if parent.is_empty() || parent == "private" || slug.is_empty() {
        return false;
    }
    let valid_segment = |seg: &str| {
        !seg.starts_with('-')
            && !seg.ends_with('-')
            && seg
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if !valid_segment(parent) || !valid_segment(slug) {
        return false;
    }
    match nonce {
        None => true,
        Some(n) => {
            n.len() == PARTITION_NONCE_LEN
                && n.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
    }
}

/// Thread-safe registry of ephemeral sub-profiles across all parent browser profiles.
pub struct SubProfileManager {
    entries: Mutex<Registry>,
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
            entries: Mutex::new(Registry::default()),
            ttl,
            max_per_profile,
        }
    }

    /// Creates or reuses (deduplicates by `(parent_profile, slug)`) an ephemeral sub-profile
    /// under `parent_profile`.
    pub fn create(&self, parent_profile: &str, name: &str) -> Result<SubProfile, SubProfileError> {
        self.create_with_note(parent_profile, name, None)
    }

    /// Atomically validates `parent_profile`, `name`, and optional `note` (<= 2048 bytes) before
    /// inserting or reusing an ephemeral sub-profile so an invalid note never leaves an orphan.
    pub fn create_with_note(
        &self,
        parent_profile: &str,
        name: &str,
        note: Option<&str>,
    ) -> Result<SubProfile, SubProfileError> {
        self.create_with_note_at(parent_profile, name, note, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::create`].
    pub fn create_at(
        &self,
        parent_profile: &str,
        name: &str,
        now: Instant,
    ) -> Result<SubProfile, SubProfileError> {
        self.create_with_note_at(parent_profile, name, None, now)
    }

    /// Deterministic-clock variant of [`Self::create_with_note`].
    pub fn create_with_note_at(
        &self,
        parent_profile: &str,
        name: &str,
        note: Option<&str>,
        now: Instant,
    ) -> Result<SubProfile, SubProfileError> {
        let canonical_parent = canonical_parent_profile(parent_profile)?;
        let slug = sanitize_slug(name).ok_or(SubProfileError::InvalidName)?;
        let validated_note = validate_note(note)?;
        let display_name = name.trim().to_string();

        let mut registry = self.entries.lock();
        Self::prune_locked(&mut registry, now, self.ttl);

        let name_key = (canonical_parent.clone(), slug.clone());
        if let Some(existing_id) = registry.by_name.get(&name_key).cloned() {
            if let Some(existing) = registry.by_id.get_mut(&existing_id) {
                existing.last_used = now;
                existing.info.last_used_at_ms = now_ms();
                if note.is_some() {
                    existing.info.note = validated_note;
                }
                return Ok(existing.info.clone());
            }
            registry.by_name.remove(&name_key);
        }

        let count_for_parent = registry
            .by_id
            .values()
            .filter(|entry| entry.info.parent_profile == canonical_parent)
            .count();
        if count_for_parent >= self.max_per_profile {
            return Err(SubProfileError::LimitReached {
                parent_profile: canonical_parent,
                max: self.max_per_profile,
            });
        }

        let id = loop {
            let (candidate, _, _) = partition_token(&canonical_parent, name)?;
            if !registry.by_id.contains_key(&candidate) {
                break candidate;
            }
        };

        let ts = now_ms();
        let info = SubProfile {
            id: id.clone(),
            parent_profile: canonical_parent,
            name: display_name,
            slug,
            note: validated_note,
            created_at_ms: ts,
            last_used_at_ms: ts,
        };
        registry.by_name.insert(name_key, id.clone());
        registry.by_id.insert(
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
        let Ok(canonical_parent) = canonical_parent_profile(parent_profile) else {
            return Vec::new();
        };
        let mut registry = self.entries.lock();
        Self::prune_locked(&mut registry, now, self.ttl);
        let mut result: Vec<SubProfile> = registry
            .by_id
            .values()
            .filter(|entry| entry.info.parent_profile == canonical_parent)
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
        let mut registry = self.entries.lock();
        Self::prune_locked(&mut registry, Instant::now(), self.ttl);
        registry.by_id.get(id).map(|entry| entry.info.clone())
    }

    /// Looks up an active sub-profile under `parent_profile` by display name, slug, or partition
    /// token `id`.
    pub fn get_by_name(&self, parent_profile: &str, name: &str) -> Option<SubProfile> {
        let canonical_parent = canonical_parent_profile(parent_profile).ok()?;
        let trimmed = name.trim();
        let mut registry = self.entries.lock();
        Self::prune_locked(&mut registry, Instant::now(), self.ttl);
        if is_valid_partition_token(trimmed) {
            return registry
                .by_id
                .get(trimmed)
                .filter(|entry| entry.info.parent_profile == canonical_parent)
                .map(|entry| entry.info.clone());
        }
        let slug = sanitize_slug(trimmed)?;
        let id = registry.by_name.get(&(canonical_parent, slug))?;
        registry.by_id.get(id).map(|entry| entry.info.clone())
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
        let canonical_parent = canonical_parent_profile(parent_profile)?;
        let trimmed_name = name.trim();
        let validated_note = validate_note(Some(text))?;
        let mut registry = self.entries.lock();
        Self::prune_locked(&mut registry, now, self.ttl);

        let target_id = if is_valid_partition_token(trimmed_name)
            && registry
                .by_id
                .get(trimmed_name)
                .is_some_and(|entry| entry.info.parent_profile == canonical_parent)
        {
            trimmed_name.to_string()
        } else {
            let slug = sanitize_slug(trimmed_name).ok_or(SubProfileError::InvalidName)?;
            registry
                .by_name
                .get(&(canonical_parent.clone(), slug))
                .cloned()
                .ok_or_else(|| SubProfileError::NotFound {
                    parent_profile: canonical_parent.clone(),
                    name: trimmed_name.to_string(),
                })?
        };

        let entry = registry
            .by_id
            .get_mut(&target_id)
            .ok_or_else(|| SubProfileError::NotFound {
                parent_profile: canonical_parent,
                name: trimmed_name.to_string(),
            })?;
        entry.info.note = validated_note;
        entry.last_used = now;
        entry.info.last_used_at_ms = now_ms();
        Ok(entry.info.clone())
    }

    /// Removes a sub-profile by `(parent_profile, name)` (or partition token `id`) and returns it.
    pub fn remove(&self, parent_profile: &str, name: &str) -> Result<SubProfile, SubProfileError> {
        let canonical_parent = canonical_parent_profile(parent_profile)?;
        let trimmed_name = name.trim();
        let mut registry = self.entries.lock();

        let target_id = if is_valid_partition_token(trimmed_name)
            && registry
                .by_id
                .get(trimmed_name)
                .is_some_and(|entry| entry.info.parent_profile == canonical_parent)
        {
            trimmed_name.to_string()
        } else {
            let slug = sanitize_slug(trimmed_name).ok_or(SubProfileError::InvalidName)?;
            registry
                .by_name
                .remove(&(canonical_parent.clone(), slug))
                .ok_or_else(|| SubProfileError::NotFound {
                    parent_profile: canonical_parent.clone(),
                    name: trimmed_name.to_string(),
                })?
        };

        let removed = registry
            .by_id
            .remove(&target_id)
            .map(|entry| entry.info)
            .ok_or_else(|| SubProfileError::NotFound {
                parent_profile: canonical_parent,
                name: trimmed_name.to_string(),
            })?;
        let name_key = (removed.parent_profile.clone(), removed.slug.clone());
        if registry.by_name.get(&name_key).map(String::as_str) == Some(target_id.as_str()) {
            registry.by_name.remove(&name_key);
        }
        Ok(removed)
    }

    /// Removes a sub-profile directly by its partition token `id`.
    pub fn remove_by_id(&self, id: &str) -> Option<SubProfile> {
        let mut registry = self.entries.lock();
        let removed = registry.by_id.remove(id).map(|entry| entry.info)?;
        let name_key = (removed.parent_profile.clone(), removed.slug.clone());
        if registry.by_name.get(&name_key).map(String::as_str) == Some(id) {
            registry.by_name.remove(&name_key);
        }
        Some(removed)
    }

    /// Refreshes the idle TTL timestamp of sub-profile `id`. Returns `true` if found.
    pub fn touch(&self, id: &str) -> bool {
        self.touch_at(id, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::touch`].
    pub fn touch_at(&self, id: &str, now: Instant) -> bool {
        let mut registry = self.entries.lock();
        let expired_key = match registry.by_id.get_mut(id) {
            Some(entry) => {
                if now.saturating_duration_since(entry.last_used) >= self.ttl {
                    Some((entry.info.parent_profile.clone(), entry.info.slug.clone()))
                } else {
                    entry.last_used = now;
                    entry.info.last_used_at_ms = now_ms();
                    return true;
                }
            }
            None => return false,
        };
        if let Some(name_key) = expired_key {
            registry.by_id.remove(id);
            if registry.by_name.get(&name_key).map(String::as_str) == Some(id) {
                registry.by_name.remove(&name_key);
            }
        }
        false
    }

    /// Removes all sub-profiles whose idle time has reached or exceeded the TTL, returning their
    /// removed partition token IDs.
    pub fn prune_expired(&self, now: Instant) -> Vec<String> {
        let mut registry = self.entries.lock();
        Self::prune_locked(&mut registry, now, self.ttl)
    }

    fn prune_locked(registry: &mut Registry, now: Instant, ttl: Duration) -> Vec<String> {
        let expired: Vec<String> = registry
            .by_id
            .iter()
            .filter(|(_, entry)| now.saturating_duration_since(entry.last_used) >= ttl)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            if let Some(entry) = registry.by_id.remove(id) {
                let name_key = (entry.info.parent_profile, entry.info.slug);
                if registry.by_name.get(&name_key).map(String::as_str) == Some(id.as_str()) {
                    registry.by_name.remove(&name_key);
                }
            }
        }
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_dedup_note_and_remove_work_with_nonced_tokens() {
        let mgr = SubProfileManager::new();
        let now = Instant::now();

        let sp = mgr.create_at("Default", "Staging QA #1", now).unwrap();
        assert!(
            sp.id.starts_with("subprofile:default:staging-qa-1:"),
            "unexpected token: {}",
            sp.id
        );
        assert_eq!(
            sp.id.len(),
            "subprofile:default:staging-qa-1:".len() + PARTITION_NONCE_LEN
        );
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
            .note_at(
                "default",
                "staging-qa-1",
                "Testing OAuth flow",
                now + Duration::from_secs(10),
            )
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
    fn preserves_exact_parent_profile_and_avoids_slug_collisions() {
        let mgr = SubProfileManager::new();
        let now = Instant::now();

        let under = mgr.create_at("work_qa", "Session One", now).unwrap();
        let dash = mgr.create_at("work-qa", "Session One", now).unwrap();
        let dotted = mgr.create_at("alice.corp", "Session One", now).unwrap();
        let mixed = mgr.create_at("WorkQA", "Session One", now).unwrap();

        assert_eq!(under.parent_profile, "work_qa");
        assert_eq!(dash.parent_profile, "work-qa");
        assert_eq!(dotted.parent_profile, "alice.corp");
        assert_eq!(mixed.parent_profile, "WorkQA");

        assert_ne!(under.id, dash.id);
        assert_eq!(mgr.list_at("work_qa", now).len(), 1);
        assert_eq!(mgr.list_at("work-qa", now).len(), 1);
        assert_eq!(mgr.list_at("work_qa", now)[0].id, under.id);
        assert_eq!(mgr.list_at("work-qa", now)[0].id, dash.id);
        assert_eq!(mgr.get_by_name("work_qa", "session-one").unwrap().id, under.id);
        assert_eq!(mgr.get_by_name("work-qa", "session-one").unwrap().id, dash.id);

        // Removing from `work_qa` does not affect `work-qa`.
        mgr.remove("work_qa", "session-one").unwrap();
        assert!(mgr.list_at("work_qa", now).is_empty());
        assert_eq!(mgr.list_at("work-qa", now).len(), 1);
    }

    #[test]
    fn recreate_after_remove_produces_distinct_partition_token() {
        let mgr = SubProfileManager::new();
        let now = Instant::now();

        let first = mgr.create_at("work_qa", "OAuth Check", now).unwrap();
        assert!(is_valid_partition_token(&first.id));
        mgr.remove("work_qa", "OAuth Check").unwrap();

        let second = mgr
            .create_at("work_qa", "OAuth Check", now + Duration::from_secs(1))
            .unwrap();
        assert!(is_valid_partition_token(&second.id));
        assert_ne!(
            first.id, second.id,
            "recreating a removed sub-profile must mint a fresh nonced partition token"
        );
        assert!(second.id.starts_with("subprofile:work-qa:oauth-check:"));
    }

    #[test]
    fn create_with_note_rejects_oversized_note_without_leaving_orphan() {
        let mgr = SubProfileManager::new();
        let oversized = "x".repeat(MAX_NOTE_LEN + 1);

        let err = mgr
            .create_with_note("alice.corp", "Billing QA", Some(&oversized))
            .unwrap_err();
        assert_eq!(err, SubProfileError::NoteTooLong { max: MAX_NOTE_LEN });
        assert!(
            mgr.list("alice.corp").is_empty(),
            "oversized note must not insert an orphan sub-profile"
        );

        let created = mgr
            .create_with_note("alice.corp", "Billing QA", Some("  testing SSO  "))
            .unwrap();
        assert_eq!(created.parent_profile, "alice.corp");
        assert_eq!(created.note.as_deref(), Some("testing SSO"));
        assert_eq!(mgr.list("alice.corp").len(), 1);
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
        for bad_parent in [
            "",
            "   ",
            "private",
            "Private",
            "PRIVATE",
            " private ",
            "private.",
            "../etc",
            "work/sub",
            "work\\sub",
            ".hidden",
            "a..b",
            "work\nqa",
            "work\0qa",
        ] {
            assert!(
                matches!(
                    mgr.create(bad_parent, "valid"),
                    Err(SubProfileError::InvalidParentProfile)
                ),
                "expected InvalidParentProfile for {bad_parent:?}"
            );
        }
        assert!(!is_valid_partition_token(""));
        assert!(!is_valid_partition_token("subprofile:private:work-1"));
        assert!(!is_valid_partition_token("subprofile:private:work-1:0123abcd"));
        assert!(!is_valid_partition_token("default:work"));
        assert!(!is_valid_partition_token("subprofile:default"));
        assert!(!is_valid_partition_token("subprofile:default:a:b"));
        assert!(!is_valid_partition_token("subprofile:default:a:0123ABCD"));
        assert!(!is_valid_partition_token("subprofile:default:a:0123abcd:extra"));
        assert!(!is_valid_partition_token("subprofile:DEFAULT:work"));
        assert!(!is_valid_partition_token("subprofile:default:has space"));
        assert!(is_valid_partition_token("subprofile:default:work-1"));
        assert!(is_valid_partition_token("subprofile:default:work-1:0123abcd"));
    }
}
