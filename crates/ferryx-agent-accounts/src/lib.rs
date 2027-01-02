//! Named Claude/Codex account profiles owned by the daemon.
//!
//! The daemon is the only authority for profiles: `<data>/agent-accounts.json` (owner-only) and
//! the managed homes under `<data>/account-homes/<id>` (owner-only). Clients name an opaque
//! `account_id`; no raw filesystem path is ever accepted from the UI or a remote request.
//!
//! Quota readings are bounded probes with explicit states: `Unknown`, `Stale` and
//! `ProbeDisabled` are never the same as `0.0%` remaining. Automatic routing is a pure scorer
//! restricted to the owner-listed fallback chain ([`routing`]); the hub persists its cursor and
//! audit rows (`ferryx_hub::account_routing`).
use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

pub mod auto_resume;
pub mod probe_claude;
pub mod probe_codex;
#[cfg(feature = "hub")]
pub mod routing;
pub mod store;
pub mod view;

pub use auto_resume::{
    select_fallback_account, snapshot_shows_recovery, AutoResumeDecision, AutoResumePolicy,
    CancelReason, FallbackCandidate, PausePhase, ResumeDispatch, ResumeTrigger, TrackedPause,
    UsageAutoResumeCoordinator, UsageLimitPause, DEFAULT_RESUME_PROMPT,
};
pub use store::{AgentAccountProfile, AgentAccountStore, AgentAccountsFile, UpsertAccountRequest};
pub use view::{
    accounts_view, project_accounts_quota, redact_quota_text, sanitize_quota_status,
    toggle_fleet_account, AccountQuotaEntry, AgentAccountsQuotaView, AgentAccountsView,
    FleetToggleReport,
};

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

/// The agent CLIs that support named account homes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountProvider {
    Claude,
    Codex,
}

impl AccountProvider {
    /// The provider name `ferryx_hub::spend_guard` keys its account chain by.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// Minimum interval between two quota probes of one profile.
    pub fn probe_cadence_ms(self) -> u64 {
        match self {
            Self::Claude => probe_claude::CLAUDE_PROBE_CADENCE_MS,
            Self::Codex => probe_codex::CODEX_PROBE_CADENCE_MS,
        }
    }

    /// The provider a launch command starts, read from its program name only (`claude`,
    /// `/usr/local/bin/codex`, `codex.cmd`). Anything else is not account-routed.
    pub fn from_command(command: &[String]) -> Option<Self> {
        let program = command.first()?.trim();
        let name = program
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(program)
            .to_ascii_lowercase();
        let stem = [".exe", ".cmd", ".bat", ".ps1"]
            .iter()
            .find_map(|suffix| name.strip_suffix(suffix))
            .unwrap_or(&name);
        match stem {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }
}

/// How trustworthy a quota reading is. Only `Fresh` numbers are current; every other state is
/// explicitly not a `0.0%` reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum QuotaStatus {
    Fresh,
    /// Older than three probe cadences; the last good numbers are kept beside it.
    Stale,
    /// Never sampled.
    Unknown,
    /// Probing is off for this profile (Claude's hidden probe is opt-in).
    ProbeDisabled,
    /// The probe stopped at an interactive prompt (auth, trust, consent) and accepted nothing.
    ProbeBlocked {
        reason: String,
    },
    ProbeError {
        code: String,
    },
}

/// One quota reading of a profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    pub five_hour_remaining_pct: Option<f64>,
    pub weekly_remaining_pct: Option<f64>,
    /// When the five-hour window resets.
    pub resets_at_ms: Option<u64>,
    /// When the weekly window resets; drives the weekly-urgency routing boost.
    #[serde(default)]
    pub weekly_resets_at_ms: Option<u64>,
    pub sampled_at_ms: u64,
    pub status: QuotaStatus,
}

impl QuotaSnapshot {
    /// A reading with no numbers in `status`.
    pub fn without_numbers(status: QuotaStatus, now_ms: u64) -> Self {
        Self {
            five_hour_remaining_pct: None,
            weekly_remaining_pct: None,
            resets_at_ms: None,
            weekly_resets_at_ms: None,
            sampled_at_ms: now_ms,
            status,
        }
    }

    pub fn unknown(now_ms: u64) -> Self {
        Self::without_numbers(QuotaStatus::Unknown, now_ms)
    }

    /// `status` for a probe that produced no new numbers. The last good numbers (and the time
    /// they were sampled) are kept, so a failed probe never reads as `0.0%`.
    pub fn carrying(previous: Option<&QuotaSnapshot>, status: QuotaStatus, now_ms: u64) -> Self {
        match previous.filter(|snapshot| snapshot.has_numbers()) {
            Some(previous) => Self {
                status,
                ..previous.clone()
            },
            None => Self::without_numbers(status, now_ms),
        }
    }

    pub fn has_numbers(&self) -> bool {
        self.five_hour_remaining_pct.is_some() || self.weekly_remaining_pct.is_some()
    }

    /// The reading as of `now_ms`: a `Fresh` one older than three cadences becomes `Stale` and
    /// keeps its numbers.
    pub fn effective(&self, now_ms: u64, cadence_ms: u64) -> Self {
        let stale_after = cadence_ms.saturating_mul(3);
        if self.status == QuotaStatus::Fresh
            && now_ms.saturating_sub(self.sampled_at_ms) > stale_after
        {
            Self {
                status: QuotaStatus::Stale,
                ..self.clone()
            }
        } else {
            self.clone()
        }
    }
}

/// Typed account failures. Messages never carry credential contents or tokens.
#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error("INVALID_ACCOUNT_ID: account ids are 1-64 characters of [A-Za-z0-9_-] starting with a letter or digit")]
    InvalidAccountId,
    #[error("ACCOUNT_NOT_FOUND: no such agent account")]
    NotFound,
    #[error("ACCOUNT_EXISTS: another account already uses this id")]
    AlreadyExists,
    #[error("PROVIDER_MISMATCH: the account belongs to another provider")]
    ProviderMismatch,
    #[error("INVALID_LABEL: labels are 1-120 characters on one line")]
    InvalidLabel,
    #[error("ACCOUNT_HOME_REJECTED: the managed account home is not a plain private directory")]
    HomeRejected,
    #[error("NO_DATA_DIR: no Ferryx data directory resolves")]
    NoDataDir,
    #[error("ACCOUNT_STORE_CORRUPT: the agent account store is unreadable")]
    StoreCorrupt,
    #[error("ACCOUNT_STORE_IO: {0}")]
    Io(String),
}

impl AccountError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidAccountId => "INVALID_ACCOUNT_ID",
            Self::NotFound => "ACCOUNT_NOT_FOUND",
            Self::AlreadyExists => "ACCOUNT_EXISTS",
            Self::ProviderMismatch => "PROVIDER_MISMATCH",
            Self::InvalidLabel => "INVALID_LABEL",
            Self::HomeRejected => "ACCOUNT_HOME_REJECTED",
            Self::NoDataDir => "NO_DATA_DIR",
            Self::StoreCorrupt => "ACCOUNT_STORE_CORRUPT",
            Self::Io(_) => "ACCOUNT_STORE_IO",
        }
    }

    fn io(error: std::io::Error) -> Self {
        Self::Io(error.kind().to_string())
    }
}

impl From<AccountError> for ferryx_foundation::ipc_error::IpcError {
    fn from(error: AccountError) -> Self {
        use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
        let code = match error {
            AccountError::InvalidAccountId
            | AccountError::InvalidLabel
            | AccountError::ProviderMismatch
            | AccountError::AlreadyExists => IpcErrorCode::InvalidArgument,
            AccountError::NotFound => IpcErrorCode::NotFound,
            AccountError::HomeRejected => IpcErrorCode::PermissionDenied,
            AccountError::NoDataDir | AccountError::StoreCorrupt | AccountError::Io(_) => {
                IpcErrorCode::InternalError
            }
        };
        IpcError::new(code, error.to_string())
            .with_details(serde_json::json!({ "code": error.code() }))
    }
}

/// Why a probe did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeSkip {
    /// Another probe of the same profile is running.
    InFlight,
    /// The last probe started less than one cadence ago.
    TooSoon { retry_at_ms: u64 },
}

#[derive(Default)]
struct GateEntry {
    in_flight: bool,
    last_started_ms: Option<u64>,
}

/// At most one probe per profile at a time, and at most one per cadence.
#[derive(Default)]
pub struct ProbeGate {
    entries: Mutex<HashMap<String, GateEntry>>,
}

impl ProbeGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn try_begin(
        &self,
        account_id: &str,
        now_ms: u64,
        cadence_ms: u64,
    ) -> Result<ProbeTicket<'_>, ProbeSkip> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = entries.entry(account_id.to_owned()).or_default();
        if entry.in_flight {
            return Err(ProbeSkip::InFlight);
        }
        if let Some(last) = entry.last_started_ms {
            let retry_at_ms = last.saturating_add(cadence_ms);
            if now_ms < retry_at_ms {
                return Err(ProbeSkip::TooSoon { retry_at_ms });
            }
        }
        entry.in_flight = true;
        entry.last_started_ms = Some(now_ms);
        Ok(ProbeTicket {
            gate: self,
            account_id: account_id.to_owned(),
        })
    }
}

/// Held while a probe runs; dropping it lets the next probe of the profile start.
pub struct ProbeTicket<'a> {
    gate: &'a ProbeGate,
    account_id: String,
}

impl Drop for ProbeTicket<'_> {
    fn drop(&mut self) {
        let mut entries = self
            .gate
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = entries.get_mut(&self.account_id) {
            entry.in_flight = false;
        }
    }
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Probes one profile now (bounded by the provider's cadence and timeout) and stores the
/// reading. Blocking: spawns the provider CLI and writes the store; call through
/// `ferryx_foundation::blocking::run_blocking`.
pub fn probe_profile_blocking(
    store: &AgentAccountStore,
    account_id: &str,
    now_ms: u64,
) -> Result<QuotaSnapshot, AccountError> {
    let profile = store.profile(account_id)?;
    let home = store.ensure_home(&profile.home_dir_name)?;
    let snapshot = match profile.provider {
        AccountProvider::Codex => probe_codex::probe(&profile, &home, now_ms),
        AccountProvider::Claude => probe_claude::probe(&profile, &home, now_ms),
    };
    // A probe that is off reports so, but never overwrites a passive reading already stored.
    if snapshot.status == QuotaStatus::ProbeDisabled {
        if let Some(previous) = &profile.last_quota {
            return Ok(previous.effective(now_ms, profile.provider.probe_cadence_ms()));
        }
    }
    if profile.last_quota.as_ref() != Some(&snapshot) {
        store.record_quota(account_id, snapshot.clone())?;
    }
    Ok(snapshot)
}

/// How often the daemon's probe scheduler wakes to look for due profiles. Well under the
/// shortest cadence, so a profile is probed within one tick of becoming due.
pub const PROBE_SCHEDULER_TICK: std::time::Duration = std::time::Duration::from_secs(60);

/// The profiles a scheduled pass probes at `now_ms`: enabled Codex profiles, and enabled Claude
/// profiles only when the owner opted into Claude's hidden probe, whose newest reading and newest
/// scheduled attempt (`attempted`, by account id) are both at least one provider cadence old. A
/// profile never read is due at once. Counting attempts keeps a failing probe, which leaves its
/// last good reading's timestamp in place, from being retried on every tick.
pub fn due_probe_ids(
    file: &AgentAccountsFile,
    attempted: &HashMap<String, u64>,
    now_ms: u64,
) -> Vec<String> {
    file.profiles
        .iter()
        .filter(|profile| profile.enabled)
        .filter(|profile| match profile.provider {
            AccountProvider::Codex => true,
            AccountProvider::Claude => profile.claude_usage_probe_opt_in,
        })
        .filter(|profile| {
            let cadence = profile.provider.probe_cadence_ms();
            let elapsed = |since: u64| now_ms.saturating_sub(since) >= cadence;
            profile
                .last_quota
                .as_ref()
                .is_none_or(|quota| elapsed(quota.sampled_at_ms))
                && attempted.get(&profile.id).is_none_or(|at| elapsed(*at))
        })
        .map(|profile| profile.id.clone())
        .collect()
}

/// Probes every due profile of `store` (see [`due_probe_ids`]) once now and then every `tick`,
/// until `keep_running` answers `false` at a wake-up or the returned handle is aborted. Profiles
/// are probed one at a time; the store read and each probe (a provider subprocess plus a store
/// write) run on the blocking pool, never on a runtime thread. A failure is logged and the next
/// tick tries again.
pub fn spawn_account_probe_scheduler(
    store: AgentAccountStore,
    tick: std::time::Duration,
    keep_running: impl Fn() -> bool + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    ferryx_foundation::task::spawn(async move {
        let mut ticks = tokio::time::interval(tick);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut attempted: HashMap<String, u64> = HashMap::new();
        loop {
            ticks.tick().await;
            if !keep_running() {
                break;
            }
            let reader = store.clone();
            let file = match ferryx_foundation::task::spawn_blocking(move || reader.load()).await {
                Ok(Ok(file)) => file,
                Ok(Err(error)) => {
                    tracing::warn!(
                        code = error.code(),
                        "Scheduled account probe could not read the store"
                    );
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, "Scheduled account probe store read did not finish");
                    continue;
                }
            };
            attempted.retain(|id, _| file.profiles.iter().any(|profile| &profile.id == id));
            for account_id in due_probe_ids(&file, &attempted, now_ms()) {
                if !keep_running() {
                    return;
                }
                let started_ms = now_ms();
                attempted.insert(account_id.clone(), started_ms);
                let prober = store.clone();
                let id = account_id.clone();
                match ferryx_foundation::task::spawn_blocking(move || {
                    probe_profile_blocking(&prober, &id, started_ms)
                })
                .await
                {
                    Ok(Ok(snapshot)) => {
                        tracing::debug!(account_id = %account_id, status = ?snapshot.status, "Scheduled account probe finished");
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(account_id = %account_id, code = error.code(), "Scheduled account probe failed");
                    }
                    Err(error) => {
                        tracing::warn!(account_id = %account_id, %error, "Scheduled account probe did not finish");
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_is_read_from_the_program_name_only() {
        let command = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| (*part).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            AccountProvider::from_command(&command(&["claude", "--resume"])),
            Some(AccountProvider::Claude)
        );
        assert_eq!(
            AccountProvider::from_command(&command(&["/usr/local/bin/codex"])),
            Some(AccountProvider::Codex)
        );
        assert_eq!(
            AccountProvider::from_command(&command(&[r"C:\npm\codex.cmd"])),
            Some(AccountProvider::Codex)
        );
        assert_eq!(
            AccountProvider::from_command(&command(&["mhc", "claude"])),
            None
        );
        assert_eq!(AccountProvider::from_command(&[]), None);
    }

    #[test]
    fn unknown_stale_and_disabled_are_distinct_from_zero_percent() {
        let zero = QuotaSnapshot {
            five_hour_remaining_pct: Some(0.0),
            weekly_remaining_pct: Some(0.0),
            resets_at_ms: None,
            weekly_resets_at_ms: None,
            sampled_at_ms: 1_000,
            status: QuotaStatus::Fresh,
        };
        let unknown = QuotaSnapshot::unknown(1_000);
        let disabled = QuotaSnapshot::without_numbers(QuotaStatus::ProbeDisabled, 1_000);
        assert_ne!(unknown, zero);
        assert_ne!(disabled, zero);
        assert_eq!(unknown.five_hour_remaining_pct, None);
        assert_eq!(disabled.weekly_remaining_pct, None);

        // Older than three cadences: stale, with the last good numbers kept.
        let stale = zero.effective(1_000 + 3 * 300_000 + 1, 300_000);
        assert_eq!(stale.status, QuotaStatus::Stale);
        assert_eq!(stale.five_hour_remaining_pct, Some(0.0));
        // Exactly three cadences is still fresh.
        assert_eq!(
            zero.effective(1_000 + 3 * 300_000, 300_000).status,
            QuotaStatus::Fresh
        );
    }

    #[test]
    fn a_failed_probe_keeps_the_last_good_numbers() {
        let good = QuotaSnapshot {
            five_hour_remaining_pct: Some(42.0),
            weekly_remaining_pct: Some(80.0),
            resets_at_ms: Some(5),
            weekly_resets_at_ms: None,
            sampled_at_ms: 10,
            status: QuotaStatus::Fresh,
        };
        let failed = QuotaSnapshot::carrying(
            Some(&good),
            QuotaStatus::ProbeError {
                code: "PROBE_TIMEOUT".into(),
            },
            99,
        );
        assert_eq!(failed.five_hour_remaining_pct, Some(42.0));
        assert_eq!(failed.sampled_at_ms, 10);
        let none = QuotaSnapshot::carrying(None, QuotaStatus::ProbeError { code: "X".into() }, 99);
        assert_eq!(none.five_hour_remaining_pct, None);
        assert_eq!(none.sampled_at_ms, 99);
    }

    #[test]
    fn the_gate_allows_one_probe_per_profile_and_cadence() {
        let gate = ProbeGate::new();
        let ticket = gate
            .try_begin("a", 1_000, 300_000)
            .expect("first probe runs");
        assert_eq!(
            gate.try_begin("a", 1_001, 300_000).err(),
            Some(ProbeSkip::InFlight)
        );
        assert!(
            gate.try_begin("b", 1_001, 300_000).is_ok(),
            "another profile is independent"
        );
        drop(ticket);
        assert_eq!(
            gate.try_begin("a", 2_000, 300_000).err(),
            Some(ProbeSkip::TooSoon {
                retry_at_ms: 301_000
            })
        );
        assert!(gate.try_begin("a", 301_000, 300_000).is_ok());
    }

    fn profile(
        id: &str,
        provider: AccountProvider,
        opt_in: bool,
        sampled_at_ms: Option<u64>,
    ) -> AgentAccountProfile {
        AgentAccountProfile {
            id: id.into(),
            provider,
            label: id.into(),
            enabled: true,
            claude_usage_probe_opt_in: opt_in,
            home_dir_name: id.into(),
            created_at_ms: 0,
            last_quota: sampled_at_ms.map(|sampled_at_ms| QuotaSnapshot {
                sampled_at_ms,
                ..QuotaSnapshot::unknown(0)
            }),
            quota_blocked_until_ms: None,
        }
    }

    #[test]
    fn the_scheduler_probes_codex_every_five_minutes_and_claude_only_when_opted_in() {
        let base = 10_000_000;
        let file = AgentAccountsFile {
            profiles: vec![
                profile("codex-a", AccountProvider::Codex, false, Some(base)),
                profile("claude-off", AccountProvider::Claude, false, None),
                profile("claude-on", AccountProvider::Claude, true, Some(base)),
                AgentAccountProfile {
                    enabled: false,
                    ..profile("codex-off", AccountProvider::Codex, false, None)
                },
                profile("codex-new", AccountProvider::Codex, false, None),
            ],
            fallback_chains: Default::default(),
        };
        let none = HashMap::new();
        // A profile never read is due at once; disabled and non-opted-in Claude profiles never are.
        assert_eq!(
            due_probe_ids(&file, &none, base),
            vec!["codex-new".to_string()]
        );
        // Just under five minutes: Codex is not due yet.
        assert_eq!(
            due_probe_ids(&file, &none, base + 299_999),
            vec!["codex-new".to_string()]
        );
        // Five minutes: Codex is due, opted-in Claude still waits for its fifteen.
        assert_eq!(
            due_probe_ids(&file, &none, base + 300_000),
            vec!["codex-a".to_string(), "codex-new".to_string()]
        );
        assert_eq!(
            due_probe_ids(&file, &none, base + 900_000),
            vec![
                "codex-a".to_string(),
                "claude-on".to_string(),
                "codex-new".to_string()
            ]
        );
        // A recent scheduled attempt holds a profile back even when its reading is old.
        let attempted = HashMap::from([
            ("codex-a".to_string(), base + 800_000),
            ("codex-new".to_string(), base + 800_000),
        ]);
        assert_eq!(
            due_probe_ids(&file, &attempted, base + 900_000),
            vec!["claude-on".to_string()]
        );
        assert_eq!(
            due_probe_ids(&file, &attempted, base + 1_100_000),
            vec![
                "codex-a".to_string(),
                "claude-on".to_string(),
                "codex-new".to_string()
            ]
        );
    }

    #[test]
    fn quota_status_serializes_with_a_state_tag() {
        let value = serde_json::to_value(QuotaStatus::ProbeBlocked {
            reason: "INTERACTIVE_PROMPT_REQUIRED".into(),
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({ "state": "probeBlocked", "reason": "INTERACTIVE_PROMPT_REQUIRED" })
        );
        assert_eq!(
            serde_json::to_value(QuotaStatus::Unknown).unwrap(),
            serde_json::json!({ "state": "unknown" })
        );
    }
}
