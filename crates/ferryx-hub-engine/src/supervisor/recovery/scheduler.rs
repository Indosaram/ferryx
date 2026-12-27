//! The recovery scheduler: a per-incident state machine over the live fleet (plan todo 4,
//! D1/D2/D4/D10). Upstream/5xx errors are one incident per host and fault generation, retried
//! on the `upstreamRetry` backoff by one probe session and swept to the other members after
//! the first success. A usage limit waits for its reset. A stalled session is cancelled and
//! resumed once, then escalated. Every incident owns one action-log row edited in place.
//!
//! Every fault comes from typed agent events (the agent's own error/quota report, its typed
//! event sequence for stalls and progress); screen text is never read. A session without typed
//! provenance is observe-only: no incident, no stop, no resume text. The one exception is a pane
//! that lost its report while recovery was on it, or while its turn ran (see [`Carried`]). Every
//! listing is the session's whole state, so a missed event leaves nothing behind to resync. A pane
//! whose agent has left it counts as gone: what is typed there goes to a shell.
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::sync::Mutex;

use super::RecoveryDeps;
use crate::supervisor::panel_contract::{
    default_rules, resume_text, ActionEntry, ActionKind, Escalation, EvidenceRef, FleetSession,
    HealthKind, PendingPrompt, RuleKind, SessionRef, StandingRule, TypedReading,
};

mod card;
mod restore;
mod tick;

/// Default retry budget of an upstream incident before it escalates (D1c), in ms. The
/// `upstreamRetry` rule's `budgetSecs` overrides it. Elapsed time alone never escalates: the
/// owner is asked only once a retry that started at or after the deadline has failed.
pub const BUDGET_MS: i64 = 20 * 60_000;
/// Default time a resume must stay fault-free before it counts as a recovery, in ms, which is
/// also how long a session may be missing from the fleet before it counts as gone. A spinner
/// or status line right after the send proves nothing: the next 502 usually arrives later.
/// The `upstreamRetry` rule's `confirmSecs` overrides it.
const CONFIRM_MS: i64 = 60_000;
const DEFAULT_BACKOFF_SECS: [i64; 4] = [60, 120, 300, 600];
const DEFAULT_EVERY_SECS: i64 = 600;
const DEFAULT_QUOTA_SECS: i64 = 600;
const DEFAULT_MAX_RESTARTS: u64 = 1;
/// Default quota resumes that hit the limit again before the incident escalates
/// (`quotaResume` `maxAttempts`).
const QUOTA_ATTEMPTS: u32 = 3;
/// Prefix of a recovery card's prompt id; the rest is the incident key.
pub use ferryx_hub_proto::supervisor::recovery::{CardError, CARD_PREFIX};

/// Why recovery will not act on a session. Never a guessed resume key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    UnknownAgent { agent: String },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownAgent { agent } => write!(f, "no known resume text for agent {agent}"),
        }
    }
}

/// The per-agent resume text, or a typed refusal.
pub fn resume_for(agent: &str) -> Result<&'static str, Refusal> {
    resume_text(agent).ok_or_else(|| Refusal::UnknownAgent {
        agent: agent.to_owned(),
    })
}

/// What an owner's tap on a recovery card does, whatever the card's wording.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Choice {
    /// Keep going with a fresh budget.
    KeepGoing,
    /// Stop the sessions of the incident that are not already resumed.
    Stop,
    /// Leave the sessions alone and close the incident.
    Leave,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    Upstream,
    Quota,
    Stall,
}

struct Incident {
    key: String,
    scope: String,
    fault: Fault,
    host: String,
    primary: SessionRef,
    title: String,
    started_ms: i64,
    /// The retry budget runs from here; an owner's "keep going" moves it.
    budget_from_ms: i64,
    attempts: u32,
    next_at_ms: i64,
    /// When the latest failed retry was started (sent, tried and the send failed, or due but
    /// impossible because its session could not be observed). The budget escalates only once
    /// this is at or after its deadline.
    failed_try_ms: Option<i64>,
    succeeded: bool,
    closed: bool,
    escalated: Option<SessionRef>,
    ever: HashSet<SessionRef>,
    done: HashSet<SessionRef>,
    /// Members that work again without a resume from here, by themselves or because the owner
    /// continued them. One that faults again is a member anew.
    left: HashSet<SessionRef>,
    /// Members of `left` that do not work: they could not be resumed, and a card of their own asked
    /// the owner about them.
    told: HashSet<SessionRef>,
    last_row: String,
    /// The kind and summary of the incident's row while that is live.
    live_row: Option<(ActionKind, String)>,
    /// The conversation open in each member the live row names, for the next run.
    conversations: HashMap<SessionRef, String>,
    /// Members the live row names as sent a resume that is not judged yet, for the next run.
    awaiting: Vec<SessionRef>,
    /// Sessions sent the resume text that then showed no output at all: neither confirmed nor
    /// failed, so never counted as resumed (H3). Retried on the backoff like a failed probe.
    silent: HashSet<SessionRef>,
    /// Stall restarts sent in this incident and the time of the last one. Per incident, so a
    /// later, distinct stall of the same session starts with a fresh budget (H1).
    restarts: u64,
    last_restart_ms: i64,
    /// Confirmed members that faulted again, with the time they may be retried.
    hold: HashMap<SessionRef, i64>,
    /// Ctrl-C was delivered but the resume text was not: only the text is retried (L3).
    stopped_pending: bool,
    /// Sessions already interrupted by an owner's "stop" tap; never interrupted twice (L3).
    stopped: HashSet<SessionRef>,
    /// What each option of the open card does, by index.
    choices: Vec<Choice>,
}

impl Incident {
    /// The sessions the incident still has: neither resumed nor working again by themselves.
    fn open_members(&self) -> Vec<&SessionRef> {
        let mut refs: Vec<&SessionRef> = self
            .ever
            .iter()
            .filter(|r| !self.done.contains(*r) && !self.left.contains(*r))
            .collect();
        refs.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        refs
    }

    /// Whether the open incident still has `r`.
    fn waits_for(&self, r: &SessionRef) -> bool {
        !self.closed && self.ever.contains(r) && !self.done.contains(r) && !self.left.contains(r)
    }
}

/// Evidence kind of a session whose resume was sent and is not judged yet.
const RESUME_SENT: &str = "resumeSent";

/// Evidence kind of the conversation a session waited in: the session and the agent's own id of the
/// conversation, with a space between them.
const CONVERSATION: &str = "conversation";

/// The conversation `evidence` names for `r`.
fn conversation_of<'a>(evidence: &'a EvidenceRef, r: &SessionRef) -> Option<&'a str> {
    if evidence.kind != CONVERSATION {
        return None;
    }
    evidence.id.strip_prefix(r.as_str())?.strip_prefix(' ')
}

/// A row an earlier run left live, with its sessions this run has not seen yet.
struct Interrupted {
    row: ActionEntry,
    waiting: HashSet<SessionRef>,
}

impl Interrupted {
    /// Whether the row says that `r` was already resumed. Only a restarted stall is cancelled.
    fn resumed(&self, r: &SessionRef) -> bool {
        self.row.kind == ActionKind::Cancelled
            || self
                .row
                .evidence
                .iter()
                .any(|e| e.kind == RESUME_SENT && e.id == r.as_str())
    }

    /// The conversation `r` waited in; a row of an older version does not name it.
    fn conversation(&self, r: &SessionRef) -> Option<&str> {
        self.row.evidence.iter().find_map(|e| conversation_of(e, r))
    }
}

/// What is known of a pane that ended, or whose agent left, while recovery waited with it.
struct Away {
    /// The fault this run read there.
    fault: Option<String>,
    conversation: Option<String>,
}

/// A pane that needs following although its daemon has no report of its agent: a daemon that
/// replaced another one only has the screen, whether this hub restarted with it or runs on
/// another computer. It is a pane a live row of an earlier run or an open incident names, or one
/// whose turn was seen running and then failed. The failure in the agent's own transcript is
/// enough to resume it if the agent is seen in the pane, as it may have left unseen meanwhile; when
/// that does not help the owner is told, once.
struct Carried {
    /// The pane's own row and card. `attempts` counts resumes that failed.
    inc: Incident,
    /// When it is resumed, known since its failure was first read.
    due_ms: Option<i64>,
    /// When its resume was sent, until that is judged.
    sent_ms: Option<i64>,
    /// Since when nothing says what the pane waits for, or that its agent is there to be resumed.
    unclear_since: Option<i64>,
    /// The id of the failure last listed for it.
    fault: Option<String>,
}

/// What moves while a running turn is alive: the agent's own reports and its terminal's output.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Activity {
    reported_at_ms: i64,
    output_at_ms: i64,
}

impl Activity {
    /// `None` when the session is not known to run a turn, or either time is not known (an older
    /// peer): such a session never counts as stalled.
    fn of(session: &FleetSession) -> Option<Self> {
        Some(Self {
            reported_at_ms: session.agent_reported_at_ms?,
            output_at_ms: session.output_at_ms?,
        })
        .filter(|_| session.screen_working == Some(true))
    }
}

#[derive(Default)]
struct State {
    incidents: Vec<Incident>,
    /// Sessions whose resume awaits judgement, with the send time.
    sent: HashMap<SessionRef, i64>,
    /// The typed event sequence consumed at the last baseline (first sight, a resume, a
    /// handled fault): only a typed fault reported after it is news, and only events after it
    /// are progress.
    base: HashMap<SessionRef, u64>,
    /// When that baseline was read, on the session's host clock: a fault from before it is old
    /// even when its id is first readable later.
    base_read_at: HashMap<SessionRef, i64>,
    /// The id of the newest typed fault each session reported.
    seen_fault: HashMap<SessionRef, String>,
    /// The fault consumed at that baseline or by the owner's choice. A transcript keeps naming
    /// its last failure while other events move the sequence, so a fault with this id is old.
    handled_fault: HashMap<SessionRef, String>,
    /// The newest activity of each session and when the hub first saw it: the quiet clock a
    /// stall is judged on.
    activity: HashMap<SessionRef, (Activity, i64)>,
    /// Every session in the fleet this pass, readable or not.
    present: HashSet<SessionRef>,
    /// Since when a tracked session has been missing from the fleet (L2).
    absent_since: HashMap<SessionRef, i64>,
    /// Sessions the owner told to leave alone or stop; cleared once healthy or gone.
    dismissed: HashSet<SessionRef>,
    /// Unknown-agent sessions with their open refusal incident (row and card).
    refused: HashMap<SessionRef, Incident>,
    /// The rows of an earlier run were read (M1).
    restored: bool,
    /// Rows an earlier run left live. A fault that still stands in one of their sessions is
    /// taken up again when the session is first seen.
    interrupted: Vec<Interrupted>,
    /// The panes that are followed without a typed report.
    carried: HashMap<SessionRef, Carried>,
    /// Sessions whose turn was seen running, with the fault listed when it was first seen: a
    /// later one is that turn's failure, also when nothing reports it.
    worked: HashMap<SessionRef, Option<String>>,
    /// When the newest closed row of an earlier run that names a session was written: a fault
    /// from before it was dealt with.
    settled: HashMap<SessionRef, i64>,
    /// Panes that ended, or whose agent left, while recovery waited with them for a limit or an
    /// outage. Their incident ends, but an agent opened there again that still stands at that fault
    /// is waited with anew.
    away: HashMap<SessionRef, Away>,
    /// The conversation last listed for each session.
    conversations: HashMap<SessionRef, String>,
    /// Fault generation per scope; bumped when an incident closes.
    gens: HashMap<String, u32>,
    /// When the first pass ran: a session first seen later whose typed state began after this
    /// reported under supervision, so its typed fault is news, not an old report.
    watching_since: Option<i64>,
    /// Every session ever observed; a returning one never replays its scrollback.
    known: HashSet<SessionRef>,
}

/// Drives recovery. `tick` is one deterministic pass; `run` repeats it.
pub struct RecoveryScheduler {
    deps: RecoveryDeps,
    state: Mutex<State>,
}

fn rule_param<'a>(
    rules: &'a [StandingRule],
    kind: RuleKind,
    key: &str,
) -> Option<&'a serde_json::Value> {
    rules
        .iter()
        .find(|r| r.kind == kind)
        .and_then(|r| r.params.get(key))
}

/// Delay before send number `attempt` (0-based) of an upstream incident.
fn backoff_ms(rules: &[StandingRule], attempt: usize) -> i64 {
    let steps: Vec<i64> = rule_param(rules, RuleKind::UpstreamRetry, "backoffSecs")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_i64())
                .filter(|s| *s > 0)
                .collect()
        })
        .unwrap_or_else(|| DEFAULT_BACKOFF_SECS.to_vec());
    let every = rule_param(rules, RuleKind::UpstreamRetry, "thenEverySecs")
        .and_then(|v| v.as_i64())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_EVERY_SECS);
    steps.get(attempt).copied().unwrap_or(every) * 1000
}

fn quota_ms(rules: &[StandingRule]) -> i64 {
    rule_param(rules, RuleKind::QuotaResume, "fallbackSecs")
        .and_then(|v| v.as_i64())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_QUOTA_SECS)
        * 1000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaResumePlan {
    pub next_account: bool,
}

impl QuotaResumePlan {
    pub fn from_rules(rules: &[StandingRule]) -> Self {
        Self {
            next_account: rule_param(rules, RuleKind::QuotaResume, "nextAccount")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        }
    }

    pub fn authorize_next_account(
        self,
        provider: &str,
        candidate_account: &str,
        daemon_chain: &[String],
    ) -> Result<(), crate::spend_guard::Refusal> {
        if !self.next_account {
            return Err(crate::spend_guard::Refusal::AccountSwitch);
        }
        crate::spend_guard::authorize_account_switch(
            provider,
            candidate_account,
            daemon_chain,
            false,
        )
    }
}

fn positive(rules: &[StandingRule], kind: RuleKind, key: &str) -> Option<u64> {
    rule_param(rules, kind, key)
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
}

fn secs_to_ms(secs: u64) -> i64 {
    i64::try_from(secs)
        .unwrap_or(i64::MAX / 1000)
        .saturating_mul(1000)
}

fn budget_ms(rules: &[StandingRule]) -> i64 {
    positive(rules, RuleKind::UpstreamRetry, "budgetSecs").map_or(BUDGET_MS, secs_to_ms)
}

fn confirm_ms(rules: &[StandingRule]) -> i64 {
    positive(rules, RuleKind::UpstreamRetry, "confirmSecs").map_or(CONFIRM_MS, secs_to_ms)
}

fn every_secs(rules: &[StandingRule]) -> i64 {
    rule_param(rules, RuleKind::UpstreamRetry, "thenEverySecs")
        .and_then(|v| v.as_i64())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_EVERY_SECS)
}

fn quota_attempts(rules: &[StandingRule]) -> u32 {
    positive(rules, RuleKind::QuotaResume, "maxAttempts")
        .map_or(QUOTA_ATTEMPTS, |n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// The text sent to resume `agent`: a rule's `resumeText` when one sets it, else the agent's
/// built-in text. `None` for an unknown agent: a rule never makes recovery guess.
fn resume_text_for(rules: &[StandingRule], agent: &str) -> Option<String> {
    let builtin = resume_for(agent).ok()?;
    let text = [
        RuleKind::UpstreamRetry,
        RuleKind::StallRestart,
        RuleKind::QuotaResume,
    ]
    .into_iter()
    .find_map(|kind| rule_param(rules, kind, "resumeText").and_then(|v| v.as_str()))
    .map(str::trim)
    .filter(|text| !text.is_empty())
    .map_or_else(|| builtin.to_owned(), str::to_owned);
    Some(text)
}

/// Whole minutes of `ms` (at least one), for owner-facing text.
fn minutes(ms: i64) -> i64 {
    (ms / 60_000).max(1)
}

fn max_restarts(rules: &[StandingRule]) -> u64 {
    rule_param(rules, RuleKind::StallRestart, "maxRestarts")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_MAX_RESTARTS)
}

fn stall_threshold_ms(rules: &[StandingRule]) -> i64 {
    rule_param(rules, RuleKind::StallRestart, "thresholdSecs")
        .and_then(|v| v.as_i64())
        .filter(|s| *s > 0)
        .unwrap_or(300)
        * 1000
}

fn sessions(n: usize) -> String {
    if n == 1 {
        "1 session".to_owned()
    } else {
        format!("{n} sessions")
    }
}

impl RecoveryScheduler {
    pub async fn authorize_next_account(
        &self,
        provider: &str,
        candidate_account: &str,
        daemon_chain: &[String],
    ) -> Result<(), crate::spend_guard::Refusal> {
        QuotaResumePlan::from_rules(&self.rules().await).authorize_next_account(
            provider,
            candidate_account,
            daemon_chain,
        )
    }

    pub fn new(deps: RecoveryDeps) -> Self {
        Self {
            deps,
            state: Mutex::new(State::default()),
        }
    }

    /// Runs `tick` every `every` until the task is dropped.
    pub async fn run(&self, every: Duration) {
        loop {
            self.tick().await;
            tokio::time::sleep(every).await;
        }
    }

    pub(super) async fn rules(&self) -> Vec<StandingRule> {
        self.deps
            .rules
            .list()
            .await
            .unwrap_or_else(|_| default_rules())
    }

    /// `false` while the owner has paused the supervisor: no autonomous action may follow.
    pub(super) async fn go(&self) -> bool {
        !self.deps.pause.paused().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_account_requires_boolean_opt_in_and_owner_chain() {
        let mut rules = default_rules();
        let chain = vec!["secondary".to_owned()];
        assert!(!QuotaResumePlan::from_rules(&[]).next_account);
        assert_eq!(
            QuotaResumePlan::from_rules(&rules).authorize_next_account(
                "unit-test-provider",
                "secondary",
                &chain
            ),
            Err(crate::spend_guard::Refusal::AccountSwitch)
        );
        for value in [
            serde_json::json!(true),
            serde_json::json!(false),
            serde_json::json!("true"),
        ] {
            rules
                .iter_mut()
                .find(|r| r.kind == RuleKind::QuotaResume)
                .unwrap()
                .params["nextAccount"] = value.clone();
            let plan = QuotaResumePlan::from_rules(&rules);
            assert_eq!(plan.next_account, value.as_bool().unwrap_or(false));
            assert_eq!(
                plan.authorize_next_account("unit-test-provider", "secondary", &chain)
                    .is_ok(),
                value == serde_json::json!(true)
            );
            assert_eq!(
                plan.authorize_next_account("unit-test-provider", "other", &chain),
                Err(crate::spend_guard::Refusal::AccountSwitch)
            );
            assert_eq!(
                plan.authorize_next_account("unit-test-provider", "secondary", &[]),
                Err(crate::spend_guard::Refusal::AccountSwitch)
            );
        }
    }
}
