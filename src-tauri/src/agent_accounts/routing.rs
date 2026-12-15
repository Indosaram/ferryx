//! Pure owner-chain account routing for automatic launches.
//!
//! Only accounts the owner listed in `fallback_chains[provider]` are ever chosen, and every
//! choice is authorized by `ferryx_hub::spend_guard::authorize_account_switch` with
//! `is_manual_human_launch = false`. An empty chain chooses nothing: the caller keeps the
//! daemon's default environment, so nothing switches silently. The cursor is passed in and the
//! next one returned; persisting it is the hub's job (`ferryx_hub::account_routing`).
use std::collections::HashSet;

use ferryx_hub::spend_guard::{account_fallback_chain, authorize_account_switch, Refusal};
use serde::Serialize;

use super::{AccountProvider, AgentAccountProfile, QuotaStatus};

/// Weight of an account whose headroom is not known (never sampled, stale, probe off/failed):
/// neither preferred nor treated as exhausted.
pub const NEUTRAL_WEIGHT: u32 = 5;
pub const MAX_WEIGHT: u32 = 10;
/// A weekly window resetting within this long with unused quota earns the urgency boost.
pub const WEEKLY_URGENCY_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;
pub const WEEKLY_URGENCY_MIN_REMAINING_PCT: f64 = 25.0;
pub const WEEKLY_URGENCY_BOOST: u32 = 3;
/// Below this weekly headroom an account is only used at the lowest weight.
pub const WEEKLY_RESERVE_PCT: f64 = 10.0;

pub const AUTOMATIC_ROUND_ROBIN_REASON: &str = "automatic_round_robin";
pub const MANUAL_SELECTION_REASON: &str = "manual_selection";

/// The account an automatic launch uses, and the cursor the hub stores for the next one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectedAccount {
    pub account_id: String,
    pub provider: AccountProvider,
    pub weight: u32,
    pub next_cursor: u64,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AccountRouteError {
    #[error("{}", .0.code())]
    Refused(Refusal),
    #[error("ALL_CHAIN_ACCOUNTS_BLOCKED")]
    AllChainAccountsBlocked,
    #[error("ACCOUNT_NOT_FOUND")]
    UnknownAccount,
    #[error("PROVIDER_MISMATCH")]
    ProviderMismatch,
}

impl AccountRouteError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Refused(refusal) => refusal.code(),
            Self::AllChainAccountsBlocked => "ALL_CHAIN_ACCOUNTS_BLOCKED",
            Self::UnknownAccount => "ACCOUNT_NOT_FOUND",
            Self::ProviderMismatch => "PROVIDER_MISMATCH",
        }
    }
}

fn pct_weight(remaining_pct: f64) -> u32 {
    if remaining_pct.is_nan() || remaining_pct <= 0.0 {
        0
    } else {
        ((remaining_pct.min(100.0) / 10.0).ceil() as u32).clamp(1, MAX_WEIGHT)
    }
}

/// The routing weight of `profile` at `now_ms`.
///
/// `Fresh` readings weigh by five-hour headroom (0 when exhausted) with a boost when a weekly
/// window with unused quota resets soon, and drop to 1 when weekly headroom is nearly gone.
/// Every other state weighs [`NEUTRAL_WEIGHT`], capped by its last good numbers but never 0:
/// an old or missing reading is not evidence of exhaustion.
pub fn account_weight(profile: &AgentAccountProfile, now_ms: u64) -> u32 {
    let Some(snapshot) = profile
        .last_quota
        .as_ref()
        .map(|snapshot| snapshot.effective(now_ms, profile.provider.probe_cadence_ms()))
    else {
        return NEUTRAL_WEIGHT;
    };
    let headroom = snapshot.five_hour_remaining_pct.map(pct_weight);
    if snapshot.status != QuotaStatus::Fresh {
        return headroom.map_or(NEUTRAL_WEIGHT, |weight| weight.clamp(1, NEUTRAL_WEIGHT));
    }
    let mut weight = headroom.unwrap_or(NEUTRAL_WEIGHT);
    if weight == 0 {
        return 0;
    }
    if let Some(weekly) = snapshot.weekly_remaining_pct {
        let resets_soon = snapshot
            .weekly_resets_at_ms
            .is_some_and(|reset| reset > now_ms && reset - now_ms <= WEEKLY_URGENCY_WINDOW_MS);
        if resets_soon && weekly >= WEEKLY_URGENCY_MIN_REMAINING_PCT {
            weight += WEEKLY_URGENCY_BOOST;
        } else if weekly < WEEKLY_RESERVE_PCT {
            weight = 1;
        }
    }
    weight
}

/// Interleaved weighted round robin over the owner chain.
///
/// * An explicitly empty `owner_chain` disables automatic routing: `Ok(None)` before any
///   `FERRYX_HUB_ACCOUNT_CHAIN_<PROVIDER>` override is consulted.
/// * Empty effective chain: `Ok(None)`, the caller keeps the default account.
/// * Chain entries that are missing, disabled or of another provider are skipped; none left is
///   `Ok(None)` as well.
/// * `quota_blocked` entries are skipped; all of them blocked is
///   `Err(AllChainAccountsBlocked)`.
/// * The schedule lists each candidate once per round while its weight exceeds the round
///   number, so heavier accounts recur more often without running back to back; `cursor`
///   indexes that schedule and `next_cursor` is `cursor + 1`.
pub fn select_automatic_account(
    provider: AccountProvider,
    profiles: &[AgentAccountProfile],
    owner_chain: &[String],
    cursor: u64,
    now_ms: u64,
) -> Result<Option<SelectedAccount>, AccountRouteError> {
    if owner_chain.is_empty() {
        return Ok(None);
    }
    let chain = account_fallback_chain(provider.as_str(), owner_chain);
    if chain.is_empty() {
        return Ok(None);
    }
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for id in &chain {
        if !seen.insert(id.as_str()) {
            continue;
        }
        let Some(profile) = profiles
            .iter()
            .find(|profile| profile.id == *id && profile.provider == provider && profile.enabled)
        else {
            continue;
        };
        authorize_account_switch(provider.as_str(), &profile.id, owner_chain, false)
            .map_err(AccountRouteError::Refused)?;
        candidates.push(profile);
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    let open: Vec<_> = candidates
        .into_iter()
        .filter(|profile| !profile.is_quota_blocked(now_ms))
        .collect();
    if open.is_empty() {
        return Err(AccountRouteError::AllChainAccountsBlocked);
    }
    let mut weighted: Vec<(&AgentAccountProfile, u32)> = open
        .iter()
        .map(|profile| (*profile, account_weight(profile, now_ms)))
        .collect();
    if weighted.iter().all(|(_, weight)| *weight == 0) {
        weighted.iter_mut().for_each(|(_, weight)| *weight = 1);
    } else {
        weighted.retain(|(_, weight)| *weight > 0);
    }
    let rounds = weighted
        .iter()
        .map(|(_, weight)| *weight)
        .max()
        .unwrap_or(1);
    let schedule: Vec<usize> = (0..rounds)
        .flat_map(|round| {
            weighted
                .iter()
                .enumerate()
                .filter(move |(_, (_, weight))| *weight > round)
                .map(|(index, _)| index)
        })
        .collect();
    let position = usize::try_from(cursor % schedule.len() as u64).unwrap_or(0);
    let (profile, weight) = weighted[schedule[position]];
    Ok(Some(SelectedAccount {
        account_id: profile.id.clone(),
        provider,
        weight,
        next_cursor: cursor.wrapping_add(1),
        reason: AUTOMATIC_ROUND_ROBIN_REASON,
    }))
}

/// Authorizes one named account. A manual human launch is never refused (quota-blocked or
/// disabled included); an automatic request outside the owner chain is
/// `Refused(Refusal::AccountSwitch)`.
pub fn authorize_account_selection(
    provider: AccountProvider,
    profiles: &[AgentAccountProfile],
    owner_chain: &[String],
    account_id: &str,
    is_manual_human_launch: bool,
) -> Result<(), AccountRouteError> {
    let profile = profiles
        .iter()
        .find(|profile| profile.id == account_id)
        .ok_or(AccountRouteError::UnknownAccount)?;
    if profile.provider != provider {
        return Err(AccountRouteError::ProviderMismatch);
    }
    authorize_account_switch(
        provider.as_str(),
        account_id,
        owner_chain,
        is_manual_human_launch,
    )
    .map_err(AccountRouteError::Refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_accounts::QuotaSnapshot;

    const NOW: u64 = 10_000_000_000;

    fn profile(id: &str, provider: AccountProvider) -> AgentAccountProfile {
        AgentAccountProfile {
            id: id.into(),
            provider,
            label: id.into(),
            enabled: true,
            claude_usage_probe_opt_in: false,
            home_dir_name: id.into(),
            created_at_ms: 0,
            last_quota: None,
            quota_blocked_until_ms: None,
        }
    }

    fn fresh(
        id: &str,
        five_hour: f64,
        weekly: Option<f64>,
        weekly_reset: Option<u64>,
    ) -> AgentAccountProfile {
        AgentAccountProfile {
            last_quota: Some(QuotaSnapshot {
                five_hour_remaining_pct: Some(five_hour),
                weekly_remaining_pct: weekly,
                resets_at_ms: None,
                weekly_resets_at_ms: weekly_reset,
                sampled_at_ms: NOW,
                status: QuotaStatus::Fresh,
            }),
            ..profile(id, AccountProvider::Codex)
        }
    }

    fn chain(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn picks(profiles: &[AgentAccountProfile], owner_chain: &[String], count: u64) -> Vec<String> {
        let mut cursor = 0;
        (0..count)
            .map(|_| {
                let selected = select_automatic_account(
                    AccountProvider::Codex,
                    profiles,
                    owner_chain,
                    cursor,
                    NOW,
                )
                .unwrap()
                .unwrap();
                assert_eq!(selected.next_cursor, cursor + 1);
                cursor = selected.next_cursor;
                selected.account_id
            })
            .collect()
    }

    #[test]
    fn an_empty_chain_selects_nothing() {
        let profiles = vec![fresh("a", 100.0, None, None)];
        assert_eq!(
            select_automatic_account(AccountProvider::Codex, &profiles, &[], 0, NOW),
            Ok(None)
        );
    }

    #[test]
    fn a_chain_without_usable_profiles_selects_nothing() {
        let disabled = AgentAccountProfile {
            enabled: false,
            ..fresh("a", 100.0, None, None)
        };
        let claude = profile("c", AccountProvider::Claude);
        assert_eq!(
            select_automatic_account(
                AccountProvider::Codex,
                &[disabled, claude],
                &chain(&["a", "c", "missing"]),
                0,
                NOW
            ),
            Ok(None)
        );
    }

    #[test]
    fn an_out_of_chain_automatic_request_is_refused_and_manual_is_not() {
        let blocked = AgentAccountProfile {
            quota_blocked_until_ms: Some(NOW + 1),
            ..fresh("b", 0.0, None, None)
        };
        let profiles = vec![fresh("a", 100.0, None, None), blocked];
        let owner_chain = chain(&["a"]);
        assert_eq!(
            authorize_account_selection(
                AccountProvider::Codex,
                &profiles,
                &owner_chain,
                "b",
                false
            ),
            Err(AccountRouteError::Refused(Refusal::AccountSwitch))
        );
        assert_eq!(
            authorize_account_selection(AccountProvider::Codex, &profiles, &[], "b", false),
            Err(AccountRouteError::Refused(Refusal::AccountSwitch))
        );
        assert_eq!(
            authorize_account_selection(
                AccountProvider::Codex,
                &profiles,
                &owner_chain,
                "a",
                false
            ),
            Ok(())
        );
        // Manual launches are never refused, even outside the chain and while quota-blocked.
        assert_eq!(
            authorize_account_selection(AccountProvider::Codex, &profiles, &owner_chain, "b", true),
            Ok(())
        );
        assert_eq!(
            authorize_account_selection(AccountProvider::Codex, &profiles, &[], "b", true),
            Ok(())
        );
        assert_eq!(
            authorize_account_selection(
                AccountProvider::Claude,
                &profiles,
                &owner_chain,
                "a",
                true
            ),
            Err(AccountRouteError::ProviderMismatch)
        );
    }

    #[test]
    fn weighted_round_robin_interleaves_by_headroom() {
        let profiles = vec![fresh("a", 100.0, None, None), fresh("b", 30.0, None, None)];
        let picked = picks(&profiles, &chain(&["a", "b"]), 13);
        assert_eq!(picked.iter().filter(|id| *id == "a").count(), 10);
        assert_eq!(picked.iter().filter(|id| *id == "b").count(), 3);
        assert_eq!(&picked[..6], &["a", "b", "a", "b", "a", "b"]);
        // The schedule repeats with the cursor.
        assert_eq!(picks(&profiles, &chain(&["a", "b"]), 26)[13..], picked[..]);
    }

    #[test]
    fn a_weekly_window_resetting_soon_with_unused_quota_is_boosted() {
        let soon = NOW + WEEKLY_URGENCY_WINDOW_MS / 2;
        let boosted = fresh("a", 30.0, Some(60.0), Some(soon));
        assert_eq!(account_weight(&boosted, NOW), 3 + WEEKLY_URGENCY_BOOST);
        let later = fresh(
            "a",
            30.0,
            Some(60.0),
            Some(NOW + 3 * WEEKLY_URGENCY_WINDOW_MS),
        );
        assert_eq!(account_weight(&later, NOW), 3);
        let reserve = fresh("a", 90.0, Some(5.0), None);
        assert_eq!(account_weight(&reserve, NOW), 1);

        let profiles = vec![boosted, fresh("b", 30.0, Some(60.0), None)];
        let picked = picks(&profiles, &chain(&["a", "b"]), 9);
        assert_eq!(picked.iter().filter(|id| *id == "a").count(), 6);
    }

    #[test]
    fn unknown_and_stale_weigh_neutral_not_exhausted() {
        let unknown = profile("u", AccountProvider::Codex);
        assert_eq!(account_weight(&unknown, NOW), NEUTRAL_WEIGHT);
        let zero = fresh("z", 0.0, None, None);
        assert_eq!(account_weight(&zero, NOW), 0);
        let stale_zero = AgentAccountProfile {
            last_quota: zero.last_quota.clone().map(|snapshot| QuotaSnapshot {
                sampled_at_ms: NOW - 4 * 300_000,
                ..snapshot
            }),
            ..zero.clone()
        };
        assert_eq!(account_weight(&stale_zero, NOW), 1);
        let stale_full = fresh("s", 100.0, None, None);
        let stale_full = AgentAccountProfile {
            last_quota: stale_full.last_quota.map(|snapshot| QuotaSnapshot {
                sampled_at_ms: NOW - 4 * 300_000,
                ..snapshot
            }),
            ..stale_full
        };
        assert_eq!(account_weight(&stale_full, NOW), NEUTRAL_WEIGHT);
        let disabled = AgentAccountProfile {
            last_quota: Some(QuotaSnapshot::without_numbers(
                QuotaStatus::ProbeDisabled,
                NOW,
            )),
            ..profile("d", AccountProvider::Codex)
        };
        assert_eq!(account_weight(&disabled, NOW), NEUTRAL_WEIGHT);

        // An exhausted fresh account yields to an unknown one.
        let picked = picks(&[zero, unknown], &chain(&["z", "u"]), 4);
        assert!(picked.iter().all(|id| id == "u"), "{picked:?}");
    }

    #[test]
    fn quota_blocked_accounts_are_skipped_until_all_are_blocked() {
        let blocked = |id: &str| AgentAccountProfile {
            quota_blocked_until_ms: Some(NOW + 1),
            ..fresh(id, 100.0, None, None)
        };
        let profiles = vec![blocked("a"), fresh("b", 10.0, None, None)];
        assert!(picks(&profiles, &chain(&["a", "b"]), 3)
            .iter()
            .all(|id| id == "b"));
        assert_eq!(
            select_automatic_account(
                AccountProvider::Codex,
                &[blocked("a"), blocked("b")],
                &chain(&["a", "b"]),
                0,
                NOW
            ),
            Err(AccountRouteError::AllChainAccountsBlocked)
        );
        // An expired block no longer counts.
        let expired = AgentAccountProfile {
            quota_blocked_until_ms: Some(NOW),
            ..fresh("a", 100.0, None, None)
        };
        assert!(select_automatic_account(
            AccountProvider::Codex,
            &[expired],
            &chain(&["a"]),
            0,
            NOW
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn all_exhausted_accounts_share_the_lowest_weight() {
        let profiles = vec![fresh("a", 0.0, None, None), fresh("b", 0.0, None, None)];
        assert_eq!(
            picks(&profiles, &chain(&["a", "b"]), 4),
            chain(&["a", "b", "a", "b"])
        );
    }
}
