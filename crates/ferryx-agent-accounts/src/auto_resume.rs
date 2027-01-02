//! Pure, deterministic single- and multi-account usage-limit auto-resume state machine.
//!
//! When a Claude or Codex session hits a usage/rate limit and auto-resume is enabled:
//! 1. If `allow_fallback_switch` is enabled and an owner-approved fallback account in
//!    `fallback_chains[provider]` has headroom (`account_weight > 0` and not quota-blocked or
//!    freshly exhausted), recommend an authorized fallback handoff (`SwitchFallbackAccount`).
//!    An empty `fallback_chains[provider]` never switches accounts.
//! 2. Otherwise enter `WaitingForReset` tracking `expected_reset_at_ms`.
//! 3. On quota probe refresh — either when `now_ms >= expected_reset_at_ms` OR early whenever a
//!    `Fresh` snapshot sampled at/after `detected_at_ms` shows `remaining_pct > 0.0` — transition
//!    to `ResumeNow` and emit an idempotent [`ResumeDispatch`] with a deterministic `request_id`
//!    per pause epoch.
//! 4. If human input occurs after `paused_at_seq` (fenced against `ferryx-agent-control`) or the
//!    user dismisses the pause, immediately cancel auto-resume (`CancelledByHumanInput`).

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::{
    account_weight, AccountProvider, AgentAccountProfile, AgentAccountsFile, QuotaSnapshot,
    QuotaStatus,
};

pub const DEFAULT_RESUME_PROMPT: &str = "Continue where you left off.";

fn default_true() -> bool {
    true
}

fn default_resume_prompt() -> String {
    DEFAULT_RESUME_PROMPT.to_owned()
}

/// Auto-resume policy for a session. Global opt-in defaults to `false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoResumePolicy {
    /// Global setting (`ferryx.agents.autoResumeOnLimitReset`, default `false`).
    #[serde(default)]
    pub enabled: bool,
    /// Optional per-session toggle (`Some(true)` forces on, `Some(false)` forces off,
    /// `None` inherits `enabled`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_override: Option<bool>,
    /// Whether owner-chain fallback handoff is attempted before waiting for reset.
    #[serde(default = "default_true")]
    pub allow_fallback_switch: bool,
    /// Continue prompt emitted on single-account auto-resume.
    #[serde(default = "default_resume_prompt")]
    pub resume_prompt: String,
}

impl Default for AutoResumePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            session_override: None,
            allow_fallback_switch: true,
            resume_prompt: default_resume_prompt(),
        }
    }
}

impl AutoResumePolicy {
    /// Effective auto-resume switch for this session: per-session override wins over global.
    pub fn is_active(&self) -> bool {
        self.session_override.unwrap_or(self.enabled)
    }

    pub fn enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }
}

/// Snapshot of a session paused due to a provider usage limit or rate limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimitPause {
    pub session_id: String,
    pub provider: AccountProvider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    pub detected_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_reset_at_ms: Option<u64>,
    pub policy: AutoResumePolicy,
    /// Pane human-input sequence watermark captured when the pause began.
    /// Any human input with sequence `> paused_at_seq` cancels auto-resume.
    pub paused_at_seq: u64,
}

impl UsageLimitPause {
    /// Deterministic idempotency key per pause epoch so downstream delivery paths never emit
    /// duplicate resume prompts for the same pause.
    pub fn resume_request_id(&self) -> String {
        format!(
            "auto-resume:{}:{}:{}",
            self.session_id, self.detected_at_ms, self.paused_at_seq
        )
    }
}

/// Lifecycle phase of a tracked usage-limit pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PausePhase {
    WaitingForReset,
    FallbackRecommended,
    ResumeDispatched,
    CancelledByHumanInput,
    Disabled,
}

/// Why auto-resume transitioned to [`AutoResumeDecision::ResumeNow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResumeTrigger {
    ResetTimeReached,
    EarlyQuotaRecovery,
}

/// Why auto-resume was cancelled before resuming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CancelReason {
    ManualTyping,
    UserDismissed,
    HumanInputFenceTripped,
}

/// Idempotent continue/resume dispatch emitted by [`UsageAutoResumeCoordinator`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeDispatch {
    pub session_id: String,
    pub provider: AccountProvider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Deterministic idempotency key per pause epoch ([`UsageLimitPause::resume_request_id`]).
    pub request_id: String,
    /// Human-input sequence watermark that must still hold when typing into the pane.
    pub expected_input_seq: u64,
    pub prompt: String,
    pub trigger: ResumeTrigger,
}

/// Decision produced by [`UsageAutoResumeCoordinator`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "camelCase")]
pub enum AutoResumeDecision {
    SwitchFallbackAccount {
        session_id: String,
        provider: AccountProvider,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_account_id: Option<String>,
        to_account_id: String,
        weight: u32,
        next_cursor: u64,
        request_id: String,
    },
    WaitUntilReset {
        session_id: String,
        provider: AccountProvider,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_reset_at_ms: Option<u64>,
    },
    ResumeNow {
        dispatch: ResumeDispatch,
    },
    CancelledByHumanInput {
        session_id: String,
        reason: CancelReason,
    },
    Disabled {
        session_id: String,
    },
}

/// Read-only view of one tracked pause inside [`UsageAutoResumeCoordinator`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackedPause {
    pub pause: UsageLimitPause,
    pub phase: PausePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_account_id: Option<String>,
}

/// Selected owner-approved fallback candidate with positive headroom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackCandidate {
    pub account_id: String,
    pub weight: u32,
    pub next_cursor: u64,
}

fn is_freshly_exhausted_snapshot(snapshot: &QuotaSnapshot) -> bool {
    if snapshot.status != QuotaStatus::Fresh {
        return false;
    }
    snapshot
        .five_hour_remaining_pct
        .is_some_and(|pct| pct.is_finite() && pct <= 0.0)
        || snapshot
            .weekly_remaining_pct
            .is_some_and(|pct| pct.is_finite() && pct <= 0.0)
}

/// True when a `Fresh` snapshot shows positive remaining quota and no exhausted window.
/// `Unknown`, `Stale`, `ProbeDisabled`, `ProbeBlocked`, and `ProbeError` never count as
/// recovered headroom.
pub fn snapshot_shows_recovery(snapshot: &QuotaSnapshot, detected_at_ms: u64) -> bool {
    if snapshot.status != QuotaStatus::Fresh || snapshot.sampled_at_ms < detected_at_ms {
        return false;
    }
    if is_freshly_exhausted_snapshot(snapshot) {
        return false;
    }
    snapshot
        .five_hour_remaining_pct
        .is_some_and(|pct| pct.is_finite() && pct > 0.0)
        || snapshot
            .weekly_remaining_pct
            .is_some_and(|pct| pct.is_finite() && pct > 0.0)
}

fn profile_has_headroom(profile: &AgentAccountProfile, now_ms: u64) -> Option<u32> {
    if !profile.enabled || profile.is_quota_blocked(now_ms) {
        return None;
    }
    if let Some(snapshot) = profile
        .last_quota
        .as_ref()
        .map(|s| s.effective(now_ms, profile.provider.probe_cadence_ms()))
    {
        if is_freshly_exhausted_snapshot(&snapshot) {
            return None;
        }
    }
    let weight = account_weight(profile, now_ms);
    (weight > 0).then_some(weight)
}

fn effective_owner_chain(provider: AccountProvider, accounts: &AgentAccountsFile) -> Vec<String> {
    let Some(owner_chain) = accounts.fallback_chains.get(&provider) else {
        return Vec::new();
    };
    if owner_chain.is_empty() {
        return Vec::new();
    }
    #[cfg(feature = "hub")]
    {
        ferryx_hub::spend_guard::account_fallback_chain(provider.as_str(), owner_chain)
    }
    #[cfg(not(feature = "hub"))]
    {
        owner_chain.clone()
    }
}

fn authorize_fallback_candidate(
    provider: AccountProvider,
    profiles: &[AgentAccountProfile],
    owner_chain: &[String],
    candidate_id: &str,
) -> bool {
    #[cfg(feature = "hub")]
    {
        crate::routing::authorize_account_selection(
            provider,
            profiles,
            owner_chain,
            candidate_id,
            false,
        )
        .is_ok()
    }
    #[cfg(not(feature = "hub"))]
    {
        !owner_chain.is_empty()
            && owner_chain.iter().any(|id| id == candidate_id)
            && profiles
                .iter()
                .any(|p| p.id == candidate_id && p.provider == provider)
    }
}

/// Selects the next owner-approved fallback account in `accounts.fallback_chains[provider]`
/// that is distinct from `current_account_id`, authorized by the owner chain, not quota-blocked,
/// and has positive headroom (`account_weight > 0` and not freshly exhausted).
pub fn select_fallback_account(
    provider: AccountProvider,
    current_account_id: Option<&str>,
    accounts: &AgentAccountsFile,
    cursor: u64,
    now_ms: u64,
) -> Option<FallbackCandidate> {
    let owner_chain = accounts.fallback_chains.get(&provider)?;
    if owner_chain.is_empty() {
        return None;
    }
    let effective_chain = effective_owner_chain(provider, accounts);
    if effective_chain.is_empty() {
        return None;
    }

    let mut seen = HashSet::new();
    let mut weighted: Vec<(&AgentAccountProfile, u32)> = Vec::new();
    for id in &effective_chain {
        if !seen.insert(id.as_str()) {
            continue;
        }
        if current_account_id.is_some_and(|current| current == id) {
            continue;
        }
        let Some(profile) = accounts
            .profiles
            .iter()
            .find(|p| p.id == *id && p.provider == provider)
        else {
            continue;
        };
        if !authorize_fallback_candidate(provider, &accounts.profiles, owner_chain, &profile.id) {
            continue;
        }
        if let Some(weight) = profile_has_headroom(profile, now_ms) {
            weighted.push((profile, weight));
        }
    }

    if weighted.is_empty() {
        return None;
    }

    // Interleaved weighted round-robin identical to `routing::select_automatic_account`.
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
    Some(FallbackCandidate {
        account_id: profile.id.clone(),
        weight,
        next_cursor: cursor.wrapping_add(1),
    })
}

/// Pure, deterministic state machine coordinating usage-limit pauses, multi-account fallback
/// recommendations, quota-reset auto-resume dispatches, and immediate human-input cancellation.
#[derive(Debug, Default, Clone)]
pub struct UsageAutoResumeCoordinator {
    pauses: BTreeMap<String, TrackedPause>,
    routing_cursors: BTreeMap<AccountProvider, u64>,
}

impl UsageAutoResumeCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the tracked pause for `session_id`, if any.
    pub fn tracked(&self, session_id: &str) -> Option<&TrackedPause> {
        self.pauses.get(session_id)
    }

    /// Returns every tracked pause in deterministic session-id order.
    pub fn tracked_all(&self) -> Vec<&TrackedPause> {
        self.pauses.values().collect()
    }

    /// Removes any pause tracking for `session_id` (e.g. when the pane exits or closes).
    pub fn clear_session(&mut self, session_id: &str) -> Option<TrackedPause> {
        self.pauses.remove(session_id)
    }

    /// Seeds the per-provider routing cursor (e.g. loaded from hub persistence).
    pub fn set_routing_cursor(&mut self, provider: AccountProvider, cursor: u64) {
        self.routing_cursors.insert(provider, cursor);
    }

    pub fn routing_cursor(&self, provider: AccountProvider) -> u64 {
        self.routing_cursors.get(&provider).copied().unwrap_or(0)
    }

    /// Handles a newly detected usage-limit hit on `pause.session_id`.
    pub fn on_limit_hit(
        &mut self,
        mut pause: UsageLimitPause,
        accounts: &AgentAccountsFile,
        now_ms: u64,
    ) -> AutoResumeDecision {
        // Fill in `expected_reset_at_ms` from the account's latest quota snapshot when the
        // limit message itself carried no timestamp.
        if pause.expected_reset_at_ms.is_none() {
            pause.expected_reset_at_ms = infer_reset_from_accounts(&pause, accounts, now_ms);
        }

        let session_id = pause.session_id.clone();
        if !pause.policy.is_active() {
            self.pauses.insert(
                session_id.clone(),
                TrackedPause {
                    pause,
                    phase: PausePhase::Disabled,
                    fallback_account_id: None,
                },
            );
            return AutoResumeDecision::Disabled { session_id };
        }

        if pause.policy.allow_fallback_switch {
            let cursor = self.routing_cursor(pause.provider);
            if let Some(candidate) = select_fallback_account(
                pause.provider,
                pause.account_id.as_deref(),
                accounts,
                cursor,
                now_ms,
            ) {
                self.routing_cursors
                    .insert(pause.provider, candidate.next_cursor);
                let request_id = pause.resume_request_id();
                let decision = AutoResumeDecision::SwitchFallbackAccount {
                    session_id: session_id.clone(),
                    provider: pause.provider,
                    from_account_id: pause.account_id.clone(),
                    to_account_id: candidate.account_id.clone(),
                    weight: candidate.weight,
                    next_cursor: candidate.next_cursor,
                    request_id,
                };
                self.pauses.insert(
                    session_id,
                    TrackedPause {
                        pause,
                        phase: PausePhase::FallbackRecommended,
                        fallback_account_id: Some(candidate.account_id),
                    },
                );
                return decision;
            }
        }

        let decision = AutoResumeDecision::WaitUntilReset {
            session_id: session_id.clone(),
            provider: pause.provider,
            account_id: pause.account_id.clone(),
            expected_reset_at_ms: pause.expected_reset_at_ms,
        };
        self.pauses.insert(
            session_id,
            TrackedPause {
                pause,
                phase: PausePhase::WaitingForReset,
                fallback_account_id: None,
            },
        );
        decision
    }

    /// Flips the one-click per-session auto-resume toggle for a currently paused session.
    pub fn set_session_auto_resume(
        &mut self,
        session_id: &str,
        enabled: bool,
        accounts: &AgentAccountsFile,
        current_input_seq: u64,
        now_ms: u64,
    ) -> Option<AutoResumeDecision> {
        let existing = self.pauses.get(session_id)?.clone();
        if matches!(
            existing.phase,
            PausePhase::ResumeDispatched | PausePhase::CancelledByHumanInput
        ) {
            return None;
        }
        if current_input_seq > existing.pause.paused_at_seq {
            return self.cancel_internal(session_id, CancelReason::HumanInputFenceTripped);
        }
        let mut updated_pause = existing.pause;
        updated_pause.policy.session_override = Some(enabled);
        if !enabled {
            self.pauses.insert(
                session_id.to_owned(),
                TrackedPause {
                    pause: updated_pause,
                    phase: PausePhase::Disabled,
                    fallback_account_id: None,
                },
            );
            return Some(AutoResumeDecision::Disabled {
                session_id: session_id.to_owned(),
            });
        }
        let decision = self.on_limit_hit(updated_pause, accounts, now_ms);
        if matches!(decision, AutoResumeDecision::WaitUntilReset { .. }) {
            if let Some(resume_or_fallback) =
                self.evaluate_session(session_id, accounts, current_input_seq, now_ms)
            {
                return Some(resume_or_fallback);
            }
        }
        Some(decision)
    }

    /// Cancels auto-resume immediately when the user manually types into `session_id`
    /// (`input_seq > paused_at_seq`).
    pub fn on_human_input(
        &mut self,
        session_id: &str,
        input_seq: u64,
    ) -> Option<AutoResumeDecision> {
        let tracked = self.pauses.get(session_id)?;
        if matches!(
            tracked.phase,
            PausePhase::ResumeDispatched | PausePhase::CancelledByHumanInput
        ) {
            return None;
        }
        if input_seq > tracked.pause.paused_at_seq {
            return self.cancel_internal(session_id, CancelReason::ManualTyping);
        }
        None
    }

    /// Cancels auto-resume immediately when the user clicks Cancel / dismisses the pause pill.
    pub fn on_user_dismiss(&mut self, session_id: &str) -> Option<AutoResumeDecision> {
        let tracked = self.pauses.get(session_id)?;
        if matches!(
            tracked.phase,
            PausePhase::ResumeDispatched | PausePhase::CancelledByHumanInput
        ) {
            return None;
        }
        self.cancel_internal(session_id, CancelReason::UserDismissed)
    }

    fn cancel_internal(
        &mut self,
        session_id: &str,
        reason: CancelReason,
    ) -> Option<AutoResumeDecision> {
        let tracked = self.pauses.get_mut(session_id)?;
        tracked.phase = PausePhase::CancelledByHumanInput;
        tracked.fallback_account_id = None;
        Some(AutoResumeDecision::CancelledByHumanInput {
            session_id: session_id.to_owned(),
            reason,
        })
    }

    /// Re-evaluates all sessions waiting for reset against refreshed account quota snapshots and
    /// each session's latest human-input sequence watermark.
    pub fn on_quota_refresh(
        &mut self,
        accounts: &AgentAccountsFile,
        current_input_seq: impl Fn(&str) -> u64,
        now_ms: u64,
    ) -> Vec<AutoResumeDecision> {
        let session_ids: Vec<String> = self.pauses.keys().cloned().collect();
        let mut decisions = Vec::new();
        for session_id in session_ids {
            let seq = current_input_seq(&session_id);
            if let Some(decision) = self.evaluate_session(&session_id, accounts, seq, now_ms) {
                decisions.push(decision);
            }
        }
        decisions
    }

    /// Re-evaluates one paused session on quota refresh or clock tick.
    ///
    /// Returns `Some(decision)` only on a state transition (`ResumeNow`, `SwitchFallbackAccount`,
    /// or `CancelledByHumanInput`), ensuring idempotent single-fire semantics per pause epoch.
    pub fn evaluate_session(
        &mut self,
        session_id: &str,
        accounts: &AgentAccountsFile,
        current_input_seq: u64,
        now_ms: u64,
    ) -> Option<AutoResumeDecision> {
        let tracked = self.pauses.get(session_id)?.clone();
        if tracked.phase != PausePhase::WaitingForReset {
            return None;
        }

        // 1. Human-input fence check always runs first.
        if current_input_seq > tracked.pause.paused_at_seq {
            return self.cancel_internal(session_id, CancelReason::HumanInputFenceTripped);
        }

        let mut pause = tracked.pause;
        if !pause.policy.is_active() {
            if let Some(entry) = self.pauses.get_mut(session_id) {
                entry.phase = PausePhase::Disabled;
            }
            return Some(AutoResumeDecision::Disabled {
                session_id: session_id.to_owned(),
            });
        }

        // Inspect the paused session's account snapshot (when using a named profile).
        let effective_snapshot = pause.account_id.as_deref().and_then(|account_id| {
            let profile = accounts
                .profiles
                .iter()
                .find(|p| p.id == account_id && p.provider == pause.provider)?;
            profile
                .last_quota
                .as_ref()
                .map(|q| q.effective(now_ms, profile.provider.probe_cadence_ms()))
        });

        // Adopt reset hint from quota probe if the pause had none yet.
        if pause.expected_reset_at_ms.is_none() {
            if let Some(inferred) = effective_snapshot
                .as_ref()
                .and_then(|snap| next_reset_from_snapshot(snap, pause.detected_at_ms))
            {
                pause.expected_reset_at_ms = Some(inferred);
                if let Some(entry) = self.pauses.get_mut(session_id) {
                    entry.pause.expected_reset_at_ms = Some(inferred);
                }
            }
        }

        // 2. Early quota recovery: a Fresh snapshot sampled at/after `detected_at_ms` shows
        // positive headroom (`remaining_pct > 0.0`) with no exhausted window.
        if let Some(snapshot) = &effective_snapshot {
            if snapshot_shows_recovery(snapshot, pause.detected_at_ms) {
                return Some(self.dispatch_resume(pause, ResumeTrigger::EarlyQuotaRecovery));
            }
        }

        // 3. Scheduled reset time reached.
        if let Some(reset_at) = pause.expected_reset_at_ms {
            if now_ms >= reset_at {
                // If a Fresh probe sampled at or after `reset_at` still proves 0.0% remaining
                // (e.g., 5h window reset while weekly cap is still 0%), do not fire a futile resume.
                let proven_still_exhausted = effective_snapshot.as_ref().is_some_and(|snap| {
                    snap.status == QuotaStatus::Fresh
                        && snap.sampled_at_ms >= reset_at
                        && is_freshly_exhausted_snapshot(snap)
                });
                if !proven_still_exhausted {
                    return Some(self.dispatch_resume(pause, ResumeTrigger::ResetTimeReached));
                }
                if let Some(next_reset) = effective_snapshot
                    .as_ref()
                    .and_then(|snap| next_reset_from_snapshot(snap, now_ms))
                {
                    if let Some(entry) = self.pauses.get_mut(session_id) {
                        entry.pause.expected_reset_at_ms = Some(next_reset);
                    }
                }
            }
        }

        // 4. Multi-account fallback recovery while waiting: if another owner-approved account in
        // `fallback_chains[provider]` now has headroom, switch immediately instead of waiting.
        if pause.policy.allow_fallback_switch {
            let cursor = self.routing_cursor(pause.provider);
            if let Some(candidate) = select_fallback_account(
                pause.provider,
                pause.account_id.as_deref(),
                accounts,
                cursor,
                now_ms,
            ) {
                self.routing_cursors
                    .insert(pause.provider, candidate.next_cursor);
                let request_id = pause.resume_request_id();
                if let Some(entry) = self.pauses.get_mut(session_id) {
                    entry.phase = PausePhase::FallbackRecommended;
                    entry.fallback_account_id = Some(candidate.account_id.clone());
                }
                return Some(AutoResumeDecision::SwitchFallbackAccount {
                    session_id: pause.session_id,
                    provider: pause.provider,
                    from_account_id: pause.account_id,
                    to_account_id: candidate.account_id,
                    weight: candidate.weight,
                    next_cursor: candidate.next_cursor,
                    request_id,
                });
            }
        }

        None
    }

    fn dispatch_resume(
        &mut self,
        pause: UsageLimitPause,
        trigger: ResumeTrigger,
    ) -> AutoResumeDecision {
        let request_id = pause.resume_request_id();
        let prompt = if pause.policy.resume_prompt.trim().is_empty() {
            default_resume_prompt()
        } else {
            pause.policy.resume_prompt.clone()
        };
        let dispatch = ResumeDispatch {
            session_id: pause.session_id.clone(),
            provider: pause.provider,
            account_id: pause.account_id.clone(),
            request_id,
            expected_input_seq: pause.paused_at_seq,
            prompt,
            trigger,
        };
        if let Some(entry) = self.pauses.get_mut(&pause.session_id) {
            entry.phase = PausePhase::ResumeDispatched;
            entry.fallback_account_id = None;
        }
        AutoResumeDecision::ResumeNow { dispatch }
    }
}

fn next_reset_from_snapshot(snapshot: &QuotaSnapshot, after_ms: u64) -> Option<u64> {
    let weekly_exhausted = snapshot
        .weekly_remaining_pct
        .is_some_and(|pct| pct.is_finite() && pct <= 0.0);
    if weekly_exhausted {
        return snapshot
            .weekly_resets_at_ms
            .filter(|&t| t > after_ms)
            .or_else(|| snapshot.resets_at_ms.filter(|&t| t > after_ms));
    }
    snapshot
        .resets_at_ms
        .filter(|&t| t > after_ms)
        .or_else(|| snapshot.weekly_resets_at_ms.filter(|&t| t > after_ms))
}

fn infer_reset_from_accounts(
    pause: &UsageLimitPause,
    accounts: &AgentAccountsFile,
    now_ms: u64,
) -> Option<u64> {
    let account_id = pause.account_id.as_deref()?;
    let profile = accounts
        .profiles
        .iter()
        .find(|p| p.id == account_id && p.provider == pause.provider)?;
    let snapshot = profile
        .last_quota
        .as_ref()?
        .effective(now_ms, profile.provider.probe_cadence_ms());
    next_reset_from_snapshot(&snapshot, pause.detected_at_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_MS: u64 = 10_000_000_000;

    fn profile(
        id: &str,
        provider: AccountProvider,
        quota: Option<QuotaSnapshot>,
    ) -> AgentAccountProfile {
        AgentAccountProfile {
            id: id.into(),
            provider,
            label: id.into(),
            enabled: true,
            claude_usage_probe_opt_in: provider == AccountProvider::Claude,
            home_dir_name: id.into(),
            created_at_ms: 0,
            last_quota: quota,
            quota_blocked_until_ms: None,
        }
    }

    fn fresh_quota(
        five_hour: Option<f64>,
        weekly: Option<f64>,
        resets_at_ms: Option<u64>,
        weekly_resets_at_ms: Option<u64>,
        sampled_at_ms: u64,
    ) -> QuotaSnapshot {
        QuotaSnapshot {
            five_hour_remaining_pct: five_hour,
            weekly_remaining_pct: weekly,
            resets_at_ms,
            weekly_resets_at_ms,
            sampled_at_ms,
            status: QuotaStatus::Fresh,
        }
    }

    fn pause(
        session_id: &str,
        provider: AccountProvider,
        account_id: Option<&str>,
        expected_reset_at_ms: Option<u64>,
        policy: AutoResumePolicy,
        paused_at_seq: u64,
    ) -> UsageLimitPause {
        UsageLimitPause {
            session_id: session_id.into(),
            provider,
            account_id: account_id.map(str::to_owned),
            detected_at_ms: BASE_MS,
            expected_reset_at_ms,
            policy,
            paused_at_seq,
        }
    }

    #[test]
    fn auto_resume_is_disabled_by_default_and_never_switches_or_resumes() {
        let mut coord = UsageAutoResumeCoordinator::new();
        let accounts = AgentAccountsFile {
            profiles: vec![
                profile(
                    "c1",
                    AccountProvider::Claude,
                    Some(fresh_quota(Some(0.0), Some(50.0), None, None, BASE_MS)),
                ),
                profile(
                    "c2",
                    AccountProvider::Claude,
                    Some(fresh_quota(Some(90.0), Some(90.0), None, None, BASE_MS)),
                ),
            ],
            fallback_chains: BTreeMap::from([(
                AccountProvider::Claude,
                vec!["c1".into(), "c2".into()],
            )]),
        };

        let policy = AutoResumePolicy::default();
        assert!(!policy.enabled);
        assert!(!policy.is_active());

        let decision = coord.on_limit_hit(
            pause(
                "sess-1",
                AccountProvider::Claude,
                Some("c1"),
                Some(BASE_MS + 60_000),
                policy,
                7,
            ),
            &accounts,
            BASE_MS,
        );
        assert_eq!(
            decision,
            AutoResumeDecision::Disabled {
                session_id: "sess-1".into()
            }
        );
        assert_eq!(coord.tracked("sess-1").unwrap().phase, PausePhase::Disabled);

        // Even after reset time passes, disabled session does not auto-resume.
        let decisions = coord.on_quota_refresh(&accounts, |_| 7, BASE_MS + 120_000);
        assert!(decisions.is_empty());
    }

    #[test]
    fn multi_account_limit_hit_switches_to_owner_approved_fallback_with_headroom() {
        let mut coord = UsageAutoResumeCoordinator::new();
        let blocked = AgentAccountProfile {
            quota_blocked_until_ms: Some(BASE_MS + 60_000),
            ..profile(
                "c-blocked",
                AccountProvider::Claude,
                Some(fresh_quota(Some(100.0), Some(100.0), None, None, BASE_MS)),
            )
        };
        let accounts = AgentAccountsFile {
            profiles: vec![
                profile(
                    "c-primary",
                    AccountProvider::Claude,
                    Some(fresh_quota(Some(0.0), Some(60.0), None, None, BASE_MS)),
                ),
                profile(
                    "c-empty",
                    AccountProvider::Claude,
                    Some(fresh_quota(Some(0.0), Some(50.0), None, None, BASE_MS)),
                ),
                blocked,
                profile(
                    "c-unlisted",
                    AccountProvider::Claude,
                    Some(fresh_quota(Some(100.0), Some(100.0), None, None, BASE_MS)),
                ),
                profile(
                    "c-backup",
                    AccountProvider::Claude,
                    Some(fresh_quota(Some(75.0), Some(80.0), None, None, BASE_MS)),
                ),
            ],
            fallback_chains: BTreeMap::from([(
                AccountProvider::Claude,
                vec![
                    "c-primary".into(),
                    "c-empty".into(),
                    "c-blocked".into(),
                    "c-backup".into(),
                ],
            )]),
        };

        let p = pause(
            "sess-multi",
            AccountProvider::Claude,
            Some("c-primary"),
            Some(BASE_MS + 3_600_000),
            AutoResumePolicy::enabled(),
            12,
        );
        let expected_req = p.resume_request_id();
        let decision = coord.on_limit_hit(p, &accounts, BASE_MS);
        assert_eq!(
            decision,
            AutoResumeDecision::SwitchFallbackAccount {
                session_id: "sess-multi".into(),
                provider: AccountProvider::Claude,
                from_account_id: Some("c-primary".into()),
                to_account_id: "c-backup".into(),
                weight: 8,
                next_cursor: 1,
                request_id: expected_req,
            }
        );
    }

    #[test]
    fn empty_fallback_chain_never_switches_accounts_and_enters_wait_until_reset() {
        let mut coord = UsageAutoResumeCoordinator::new();
        let accounts = AgentAccountsFile {
            profiles: vec![
                profile(
                    "x1",
                    AccountProvider::Codex,
                    Some(fresh_quota(Some(0.0), Some(50.0), None, None, BASE_MS)),
                ),
                profile(
                    "x2",
                    AccountProvider::Codex,
                    Some(fresh_quota(Some(100.0), Some(100.0), None, None, BASE_MS)),
                ),
            ],
            fallback_chains: BTreeMap::new(),
        };

        let decision = coord.on_limit_hit(
            pause(
                "sess-single",
                AccountProvider::Codex,
                Some("x1"),
                Some(BASE_MS + 600_000),
                AutoResumePolicy::enabled(),
                4,
            ),
            &accounts,
            BASE_MS,
        );
        assert_eq!(
            decision,
            AutoResumeDecision::WaitUntilReset {
                session_id: "sess-single".into(),
                provider: AccountProvider::Codex,
                account_id: Some("x1".into()),
                expected_reset_at_ms: Some(BASE_MS + 600_000),
            }
        );
    }

    #[test]
    fn waits_until_reset_then_emits_idempotent_resume_once() {
        let mut coord = UsageAutoResumeCoordinator::new();
        let reset_at = BASE_MS + 600_000;
        let accounts = AgentAccountsFile::default();
        let p = pause(
            "sess-1",
            AccountProvider::Codex,
            None,
            Some(reset_at),
            AutoResumePolicy::enabled(),
            9,
        );
        let req_id = p.resume_request_id();
        assert_eq!(
            coord.on_limit_hit(p, &accounts, BASE_MS),
            AutoResumeDecision::WaitUntilReset {
                session_id: "sess-1".into(),
                provider: AccountProvider::Codex,
                account_id: None,
                expected_reset_at_ms: Some(reset_at),
            }
        );

        // Before reset: no transition.
        assert!(coord
            .on_quota_refresh(&accounts, |_| 9, reset_at - 1)
            .is_empty());

        // At reset: emits ResumeNow with deterministic request_id.
        let decisions = coord.on_quota_refresh(&accounts, |_| 9, reset_at);
        assert_eq!(
            decisions,
            vec![AutoResumeDecision::ResumeNow {
                dispatch: ResumeDispatch {
                    session_id: "sess-1".into(),
                    provider: AccountProvider::Codex,
                    account_id: None,
                    request_id: req_id,
                    expected_input_seq: 9,
                    prompt: DEFAULT_RESUME_PROMPT.into(),
                    trigger: ResumeTrigger::ResetTimeReached,
                }
            }]
        );

        // Idempotent: repeated refreshes never emit a second dispatch for the same pause epoch.
        assert!(coord
            .on_quota_refresh(&accounts, |_| 9, reset_at + 5_000)
            .is_empty());
    }

    #[test]
    fn early_fresh_quota_recovery_resumes_before_expected_reset_but_stale_does_not() {
        let mut coord = UsageAutoResumeCoordinator::new();
        let reset_at = BASE_MS + 3_600_000;
        let exhausted = AgentAccountsFile {
            profiles: vec![profile(
                "x1",
                AccountProvider::Codex,
                Some(fresh_quota(
                    Some(0.0),
                    Some(80.0),
                    Some(reset_at),
                    None,
                    BASE_MS,
                )),
            )],
            fallback_chains: BTreeMap::new(),
        };
        coord.on_limit_hit(
            pause(
                "sess-early",
                AccountProvider::Codex,
                Some("x1"),
                Some(reset_at),
                AutoResumePolicy::enabled(),
                3,
            ),
            &exhausted,
            BASE_MS,
        );

        // Stale or Unknown snapshots never trigger early recovery.
        let stale = AgentAccountsFile {
            profiles: vec![profile(
                "x1",
                AccountProvider::Codex,
                Some(QuotaSnapshot {
                    five_hour_remaining_pct: Some(50.0),
                    weekly_remaining_pct: Some(80.0),
                    resets_at_ms: Some(reset_at),
                    weekly_resets_at_ms: None,
                    sampled_at_ms: BASE_MS + 60_000,
                    status: QuotaStatus::Stale,
                }),
            )],
            fallback_chains: BTreeMap::new(),
        };
        assert!(coord
            .on_quota_refresh(&stale, |_| 3, BASE_MS + 60_000)
            .is_empty());

        // Pre-pause Fresh snapshot (sampled_at_ms < detected_at_ms) never triggers early recovery.
        let pre_pause = AgentAccountsFile {
            profiles: vec![profile(
                "x1",
                AccountProvider::Codex,
                Some(fresh_quota(
                    Some(40.0),
                    Some(80.0),
                    Some(reset_at),
                    None,
                    BASE_MS - 1,
                )),
            )],
            fallback_chains: BTreeMap::new(),
        };
        assert!(coord
            .on_quota_refresh(&pre_pause, |_| 3, BASE_MS + 60_000)
            .is_empty());

        // Fresh post-pause reading showing positive headroom triggers EarlyQuotaRecovery!
        let recovered = AgentAccountsFile {
            profiles: vec![profile(
                "x1",
                AccountProvider::Codex,
                Some(fresh_quota(
                    Some(100.0),
                    Some(80.0),
                    Some(reset_at + 18_000_000),
                    None,
                    BASE_MS + 120_000,
                )),
            )],
            fallback_chains: BTreeMap::new(),
        };
        let decisions = coord.on_quota_refresh(&recovered, |_| 3, BASE_MS + 120_000);
        assert_eq!(decisions.len(), 1);
        match &decisions[0] {
            AutoResumeDecision::ResumeNow { dispatch } => {
                assert_eq!(dispatch.trigger, ResumeTrigger::EarlyQuotaRecovery);
                assert_eq!(dispatch.session_id, "sess-early");
                assert_eq!(dispatch.account_id.as_deref(), Some("x1"));
            }
            other => panic!("expected ResumeNow, got {other:?}"),
        }
    }

    #[test]
    fn manual_typing_and_fence_trip_cancel_auto_resume_immediately() {
        let mut coord = UsageAutoResumeCoordinator::new();
        let reset_at = BASE_MS + 60_000;
        let accounts = AgentAccountsFile::default();

        coord.on_limit_hit(
            pause(
                "sess-a",
                AccountProvider::Claude,
                None,
                Some(reset_at),
                AutoResumePolicy::enabled(),
                10,
            ),
            &accounts,
            BASE_MS,
        );
        coord.on_limit_hit(
            pause(
                "sess-b",
                AccountProvider::Codex,
                None,
                Some(reset_at),
                AutoResumePolicy::enabled(),
                20,
            ),
            &accounts,
            BASE_MS,
        );

        // Input at or below paused_at_seq does not cancel.
        assert_eq!(coord.on_human_input("sess-a", 10), None);
        // Manual typing after paused_at_seq cancels sess-a immediately.
        assert_eq!(
            coord.on_human_input("sess-a", 11),
            Some(AutoResumeDecision::CancelledByHumanInput {
                session_id: "sess-a".into(),
                reason: CancelReason::ManualTyping,
            })
        );

        // Even at reset time, sess-a stays cancelled; sess-b is fenced if seq advanced!
        let decisions = coord.on_quota_refresh(
            &accounts,
            |sid| if sid == "sess-b" { 21 } else { 11 },
            reset_at,
        );
        assert_eq!(
            decisions,
            vec![AutoResumeDecision::CancelledByHumanInput {
                session_id: "sess-b".into(),
                reason: CancelReason::HumanInputFenceTripped,
            }]
        );
    }

    #[test]
    fn user_dismiss_and_per_session_toggle_work_while_paused() {
        let mut coord = UsageAutoResumeCoordinator::new();
        let reset_at = BASE_MS + 300_000;
        let accounts = AgentAccountsFile::default();

        // Start paused with global auto-resume OFF.
        assert_eq!(
            coord.on_limit_hit(
                pause(
                    "sess-toggle",
                    AccountProvider::Claude,
                    None,
                    Some(reset_at),
                    AutoResumePolicy::default(),
                    5,
                ),
                &accounts,
                BASE_MS,
            ),
            AutoResumeDecision::Disabled {
                session_id: "sess-toggle".into()
            }
        );

        // One-click per-session toggle ON transitions straight into WaitingForReset.
        let toggled_on =
            coord.set_session_auto_resume("sess-toggle", true, &accounts, 5, BASE_MS + 10_000);
        assert_eq!(
            toggled_on,
            Some(AutoResumeDecision::WaitUntilReset {
                session_id: "sess-toggle".into(),
                provider: AccountProvider::Claude,
                account_id: None,
                expected_reset_at_ms: Some(reset_at),
            })
        );

        // User clicking Cancel dismisses immediately.
        assert_eq!(
            coord.on_user_dismiss("sess-toggle"),
            Some(AutoResumeDecision::CancelledByHumanInput {
                session_id: "sess-toggle".into(),
                reason: CancelReason::UserDismissed,
            })
        );
        assert!(coord
            .on_quota_refresh(&accounts, |_| 5, reset_at + 1000)
            .is_empty());
    }

    #[test]
    fn weekly_still_exhausted_at_five_hour_reset_defers_to_weekly_reset() {
        let mut coord = UsageAutoResumeCoordinator::new();
        let five_h_reset = BASE_MS + 60_000;
        let weekly_reset = BASE_MS + 86_400_000;
        let accounts_at_hit = AgentAccountsFile {
            profiles: vec![profile(
                "c1",
                AccountProvider::Claude,
                Some(fresh_quota(
                    Some(0.0),
                    Some(0.0),
                    Some(five_h_reset),
                    Some(weekly_reset),
                    BASE_MS,
                )),
            )],
            fallback_chains: BTreeMap::new(),
        };
        coord.on_limit_hit(
            pause(
                "sess-w",
                AccountProvider::Claude,
                Some("c1"),
                Some(five_h_reset),
                AutoResumePolicy::enabled(),
                1,
            ),
            &accounts_at_hit,
            BASE_MS,
        );

        // At five_h_reset, a fresh probe shows 5h recovered to 100%, but weekly is still 0%!
        let accounts_at_5h = AgentAccountsFile {
            profiles: vec![profile(
                "c1",
                AccountProvider::Claude,
                Some(fresh_quota(
                    Some(100.0),
                    Some(0.0),
                    Some(five_h_reset + 18_000_000),
                    Some(weekly_reset),
                    five_h_reset,
                )),
            )],
            fallback_chains: BTreeMap::new(),
        };
        assert!(coord
            .on_quota_refresh(&accounts_at_5h, |_| 1, five_h_reset)
            .is_empty());
        assert_eq!(
            coord.tracked("sess-w").unwrap().pause.expected_reset_at_ms,
            Some(weekly_reset)
        );
    }

    #[test]
    fn fallback_recovering_while_waiting_triggers_switch() {
        let mut coord = UsageAutoResumeCoordinator::new();
        let reset_a = BASE_MS + 3_600_000;
        let both_exhausted = AgentAccountsFile {
            profiles: vec![
                profile(
                    "x1",
                    AccountProvider::Codex,
                    Some(fresh_quota(
                        Some(0.0),
                        Some(50.0),
                        Some(reset_a),
                        None,
                        BASE_MS,
                    )),
                ),
                profile(
                    "x2",
                    AccountProvider::Codex,
                    Some(fresh_quota(
                        Some(0.0),
                        Some(50.0),
                        Some(BASE_MS + 60_000),
                        None,
                        BASE_MS,
                    )),
                ),
            ],
            fallback_chains: BTreeMap::from([(
                AccountProvider::Codex,
                vec!["x1".into(), "x2".into()],
            )]),
        };
        assert!(matches!(
            coord.on_limit_hit(
                pause(
                    "sess-wait-fb",
                    AccountProvider::Codex,
                    Some("x1"),
                    Some(reset_a),
                    AutoResumePolicy::enabled(),
                    2,
                ),
                &both_exhausted,
                BASE_MS,
            ),
            AutoResumeDecision::WaitUntilReset { .. }
        ));

        // 60s later, x2 recovers while x1 is still exhausted -> switch to x2!
        let x2_recovered = AgentAccountsFile {
            profiles: vec![
                profile(
                    "x1",
                    AccountProvider::Codex,
                    Some(fresh_quota(
                        Some(0.0),
                        Some(50.0),
                        Some(reset_a),
                        None,
                        BASE_MS + 60_000,
                    )),
                ),
                profile(
                    "x2",
                    AccountProvider::Codex,
                    Some(fresh_quota(
                        Some(100.0),
                        Some(50.0),
                        None,
                        None,
                        BASE_MS + 60_000,
                    )),
                ),
            ],
            fallback_chains: BTreeMap::from([(
                AccountProvider::Codex,
                vec!["x1".into(), "x2".into()],
            )]),
        };
        let decisions = coord.on_quota_refresh(&x2_recovered, |_| 2, BASE_MS + 60_000);
        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            &decisions[0],
            AutoResumeDecision::SwitchFallbackAccount {
                to_account_id,
                ..
            } if to_account_id == "x2"
        ));
    }
}
