//! Task grants: one owner decision that covers a bounded number of later uses.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::audit::Event;
use crate::lease::{is_interpreter, Purpose, MAX_TTL};
use crate::store::ItemId;

use super::broker::{now_secs, Broker, BrokerError};
use super::protocol::WirePurpose;
use super::signed_row;

const GRANTS_KEY: &str = "task_grants";
/// Each use still gets its own lease, valid only long enough to perform that use.
pub(super) const USE_TTL: Duration = Duration::from_secs(60);

/// How long and how often an approval may be reused.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrantLimits {
    /// Lifetime in seconds.
    pub ttl_seconds: i64,
    /// Total number of uses.
    pub max_uses: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TaskGrant {
    id: Uuid,
    /// Exact principal, or a prefix ending in `*`.
    principal: String,
    item_id: ItemId,
    purpose: Purpose,
    expires_at: i64,
    uses_left: u32,
}

/// Owner-visible view of one grant.
#[derive(Clone, Debug, Serialize)]
pub struct GrantSummary {
    /// Grant identifier.
    pub id: Uuid,
    /// Principal scope.
    pub principal: String,
    /// Covered item.
    pub item_id: ItemId,
    /// Covered operation.
    pub purpose: WirePurpose,
    /// Expiry as Unix seconds.
    pub expires_at: i64,
    /// Remaining uses.
    pub uses_left: u32,
}

impl TaskGrant {
    fn covers(&self, principal: &str, item_id: &ItemId, purpose: &Purpose, now: i64) -> bool {
        self.uses_left > 0
            && now < self.expires_at
            && self.item_id == *item_id
            && principal_matches(&self.principal, principal)
            && purpose_covers(&self.purpose, purpose)
    }
}

fn principal_matches(scope: &str, principal: &str) -> bool {
    match scope.strip_suffix('*') {
        Some(prefix) => principal.starts_with(prefix),
        None => scope == principal,
    }
}

/// A scope must stop at a `:` or `/` boundary, so it cannot match a longer sibling name.
fn valid_scope(scope: &str) -> bool {
    match scope.strip_suffix('*') {
        Some(prefix) => prefix.len() > 1 && prefix.ends_with([':', '/']) && !prefix.contains('*'),
        None => !scope.is_empty() && !scope.contains('*') && scope != "anonymous",
    }
}

/// An interpreter's arguments are the code it runs, so they must match exactly. Any other
/// program is pinned by its bytes and may be called with different arguments.
fn purpose_covers(granted: &Purpose, wanted: &Purpose) -> bool {
    match (granted, wanted) {
        (
            Purpose::Exec {
                program_path: granted_path,
                program_sha256: granted_sha,
                argv_template: granted_argv,
                env_name: granted_env,
                ..
            },
            Purpose::Exec {
                program_path,
                program_sha256,
                argv_template,
                env_name,
                ..
            },
        ) => {
            granted_path == program_path
                && granted_sha == program_sha256
                && granted_env == env_name
                && (!is_interpreter(program_path) || granted_argv == argv_template)
        }
        _ => granted == wanted,
    }
}

impl Broker {
    /// Lists live grants.
    ///
    /// # Errors
    /// Returns store or integrity failures.
    pub fn owner_grants_list(&self) -> Result<Vec<GrantSummary>, BrokerError> {
        let _guard = self.grants_lock()?;
        Ok(self
            .live_grants()?
            .into_iter()
            .map(|grant| GrantSummary {
                id: grant.id,
                principal: grant.principal,
                item_id: grant.item_id,
                purpose: WirePurpose::from_lease(&grant.purpose),
                expires_at: grant.expires_at,
                uses_left: grant.uses_left,
            })
            .collect())
    }

    /// Creates a grant before the work starts, after presence.
    ///
    /// # Errors
    /// Returns validation, presence or store failures.
    pub fn owner_grant_create(
        &self,
        principal: &str,
        item_id: &ItemId,
        purpose: Purpose,
        limits: GrantLimits,
    ) -> Result<Uuid, BrokerError> {
        let title = self.store()?.get(item_id)?.item.title;
        validate(principal, limits)?;
        self.confirm_owner(&format!(
            "let {principal} use \"{title}\" {} times without asking again",
            limits.max_uses
        ))?;
        self.add_grant(principal, item_id, purpose, limits)
    }

    /// Records a grant the owner has already confirmed.
    pub(super) fn add_grant(
        &self,
        principal: &str,
        item_id: &ItemId,
        purpose: Purpose,
        limits: GrantLimits,
    ) -> Result<Uuid, BrokerError> {
        validate(principal, limits)?;
        let id = Uuid::new_v4();
        let _guard = self.grants_lock()?;
        let mut grants = self.live_grants()?;
        grants.push(TaskGrant {
            id,
            principal: principal.to_owned(),
            item_id: item_id.clone(),
            purpose,
            expires_at: now_secs().saturating_add(limits.ttl_seconds),
            uses_left: limits.max_uses,
        });
        signed_row::save(&mut self.store()?, &self.identity, GRANTS_KEY, &grants)?;
        self.record(
            Event::Approved,
            principal,
            Some(item_id.clone()),
            None,
            Some("task_grant".to_owned()),
            None,
        )?;
        Ok(id)
    }

    /// Removes grants the predicate selects. Narrowing access needs no presence.
    pub(super) fn drop_grants(
        &self,
        remove: impl Fn(&Uuid, &str, &ItemId) -> bool,
    ) -> Result<usize, BrokerError> {
        let _guard = self.grants_lock()?;
        let mut grants = self.live_grants()?;
        let before = grants.len();
        grants.retain(|grant| !remove(&grant.id, &grant.principal, &grant.item_id));
        let removed = before - grants.len();
        if removed > 0 {
            signed_row::save(&mut self.store()?, &self.identity, GRANTS_KEY, &grants)?;
        }
        Ok(removed)
    }

    /// Consumes one use of a matching grant. The use is persisted before the caller proceeds.
    pub(super) fn consume_grant(
        &self,
        principal: &str,
        item_id: &ItemId,
        purpose: &Purpose,
    ) -> Result<bool, BrokerError> {
        let _guard = self.grants_lock()?;
        let mut grants = self.live_grants()?;
        let now = now_secs();
        let Some(grant) = grants
            .iter_mut()
            .find(|grant| grant.covers(principal, item_id, purpose, now))
        else {
            return Ok(false);
        };
        grant.uses_left -= 1;
        signed_row::save(&mut self.store()?, &self.identity, GRANTS_KEY, &grants)?;
        Ok(true)
    }

    /// An untrusted row yields no grants: the owner is asked again instead.
    fn live_grants(&self) -> Result<Vec<TaskGrant>, BrokerError> {
        let mut grants: Vec<TaskGrant> =
            signed_row::load(&self.store()?, &self.identity, GRANTS_KEY).unwrap_or_default();
        let now = now_secs();
        grants.retain(|grant| grant.uses_left > 0 && now < grant.expires_at);
        Ok(grants)
    }
}

pub(super) fn validate(principal: &str, limits: GrantLimits) -> Result<(), BrokerError> {
    if !valid_scope(principal) {
        return Err(BrokerError::BadRequest(
            "grant principal must be exact or end in ':*' or '/*'".to_owned(),
        ));
    }
    if !(1..=MAX_TTL).contains(&limits.ttl_seconds) || limits.max_uses == 0 {
        return Err(BrokerError::BadRequest(
            "grant lifetime or use count is out of range".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::ArgSlot;

    fn exec(program: &str, arg: &str) -> Purpose {
        Purpose::Exec {
            program_path: program.into(),
            program_sha256: [7; 32],
            argv_template: vec![ArgSlot::Literal(arg.to_owned())],
            env_name: "TOKEN".to_owned(),
            interpreter_approved: false,
        }
    }

    #[test]
    fn a_scope_matches_only_whole_name_segments() {
        assert!(valid_scope("ferryx-supervisor:thread-1:*"));
        assert!(principal_matches("task:1:*", "task:1:turn"));
        assert!(!principal_matches("task:1:*", "task:12:turn"));
        for scope in ["*", "", "task:1*", ":*", "a*b:*", "anonymous"] {
            assert!(!valid_scope(scope), "{scope}");
        }
    }

    #[test]
    fn an_interpreter_grant_covers_only_the_approved_code() {
        let approved = exec("/usr/bin/python3", "job.py");
        assert!(purpose_covers(
            &approved,
            &exec("/usr/bin/python3", "job.py")
        ));
        assert!(!purpose_covers(
            &approved,
            &exec("/usr/bin/python3", "evil.py")
        ));
        assert!(purpose_covers(
            &exec("/usr/bin/gh", "a"),
            &exec("/usr/bin/gh", "b")
        ));
    }
}
