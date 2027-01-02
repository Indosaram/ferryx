//! Supervisor fence ratchet (GAP-4).
//!
//! Fences are per supervisor bot (plan per-supervisor-lease D13): each bot has its own lease and
//! fence sequence, so the ratchet keeps one maximum per `(account, supervisorId)`. A fence
//! without a `supervisorId` is the `default` bot's, and the legacy account-only entry of
//! `supervisor-fence.json` is the `default` entry (D21).
//!
//! Only the account's supervisor lease holder may type into agent panes. Every supervisor
//! agent-control request carries the holder's lease fence and the relay account it was issued
//! for (`supervisorFence` / `supervisorAccount` on the daemon wire, the paired send body and
//! `POST supervisor/fence`). The executing daemon keeps the highest fence it has seen per
//! account in `supervisor-fence.json` (0600, atomic) and refuses a lower one with
//! [`STALE_SUPERVISOR_FENCE`] before anything runs; a higher one raises the stored maximum
//! before the request executes. A request without a fence is user or manual control and is
//! never fenced.
//!
//! The sending side asks a [`SupervisorFenceSource`] (the daemon lease client) right before
//! every supervisor input: a machine that is not the holder now refuses the send instead of
//! stamping a fence ([`SUPERVISOR_NOT_HOLDER`], never [`STALE_SUPERVISOR_FENCE`]: no daemon
//! refused anything). Fence 0 (unleased mode, a Provisional hub, a reset capability latch) is
//! sent unfenced.
//!
//! A `supervisor-fence.json` that exists but cannot be read or parsed is not an empty ratchet:
//! fenced requests are refused [`SUPERVISOR_FENCE_UNAVAILABLE`] until a holder's fence push
//! ([`FenceRatchet::admit_push`]) rewrites the file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use ferryx_agent_control_proto::fence::default_supervisor_id;
pub use ferryx_agent_control_proto::fence::{
    wire, FenceRefusal, SupervisorFence, STALE_SUPERVISOR_FENCE, SUPERVISOR_BOTS_CAPABILITY,
    SUPERVISOR_FENCE_CAPABILITY, SUPERVISOR_FENCE_UNAVAILABLE, SUPERVISOR_NOT_HOLDER,
    SUPERVISOR_PEER_TOO_OLD, SUPERVISOR_WORK_CORE_CAPABILITY,
};

/// The durable per-account maximum, beside the agent-control settings.
pub const SUPERVISOR_FENCE_FILE: &str = "supervisor-fence.json";

/// The ratchet key: relay account user id and supervisor bot id.
type FenceKey = (String, String);

/// `supervisor-fence.json`. `maxFence` is the account-only map every older daemon reads and
/// writes: it holds the `default` bot's maximum, so a legacy file is read as
/// `(account, "default")` and a rollback keeps ratcheting `default`. Other bots live in
/// `maxFenceByBot` (account -> bot -> maximum), which older daemons ignore.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedFences {
    #[serde(default)]
    max_fence: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    max_fence_by_bot: BTreeMap<String, BTreeMap<String, u64>>,
}

impl PersistedFences {
    fn into_keys(self) -> BTreeMap<FenceKey, u64> {
        let mut max = BTreeMap::new();
        for (account, fence) in self.max_fence {
            max.insert((account, default_supervisor_id()), fence);
        }
        for (account, bots) in self.max_fence_by_bot {
            for (bot, fence) in bots {
                let entry = max.entry((account.clone(), bot)).or_insert(0);
                *entry = (*entry).max(fence);
            }
        }
        max
    }

    fn from_keys(max: &BTreeMap<FenceKey, u64>) -> Self {
        let mut saved = Self::default();
        for ((account, bot), fence) in max {
            if *bot == ferryx_hub_proto::supervisor_home::DEFAULT_SUPERVISOR_ID {
                saved.max_fence.insert(account.clone(), *fence);
            } else {
                saved
                    .max_fence_by_bot
                    .entry(account.clone())
                    .or_default()
                    .insert(bot.clone(), *fence);
            }
        }
        saved
    }
}

/// The saved maximum; a missing file is a fresh install. Any other read or parse failure is
/// `Err`: the ratchet does not know the maximum and must not start from zero.
fn read_fences(path: &Path) -> Result<BTreeMap<FenceKey, u64>, String> {
    match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "supervisor fences are unreadable; fenced requests are refused until the holder's fence push rewrites them");
            Err(error.to_string())
        }
        Ok(bytes) => match serde_json::from_slice::<PersistedFences>(&bytes) {
            Ok(saved) => Ok(saved.into_keys()),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "supervisor fences are unreadable; fenced requests are refused until the holder's fence push rewrites them");
                Err(error.to_string())
            }
        },
    }
}

#[derive(Debug, Default)]
struct Fences {
    max: BTreeMap<FenceKey, u64>,
    /// Why the saved maximum could not be read; `Some` refuses fenced requests until a push
    /// rewrites the file.
    unreadable: Option<String>,
}

/// The executing daemon's durable fence maximum per `(account, supervisor bot)`.
#[derive(Debug)]
pub struct FenceRatchet {
    /// `None` keeps the maximum in memory only (legacy and test gateways).
    path: Option<PathBuf>,
    /// Held across the store write, so two fenced requests ratchet one after the other.
    max: tokio::sync::Mutex<Fences>,
}

impl FenceRatchet {
    /// The maximum saved at `path`. A missing file is a fresh install; an unreadable one
    /// refuses fenced requests until [`Self::admit_push`] rewrites it.
    pub fn load(path: Option<PathBuf>) -> Self {
        let fences = match path.as_deref().map(read_fences).transpose() {
            Ok(max) => Fences {
                max: max.unwrap_or_default(),
                unreadable: None,
            },
            Err(why) => Fences {
                max: BTreeMap::new(),
                unreadable: Some(why),
            },
        };
        Self {
            path,
            max: tokio::sync::Mutex::new(fences),
        }
    }

    /// The stored maximum of the `default` bot for `account` (0 when none was seen).
    pub async fn max_for(&self, account: &str) -> u64 {
        self.max_for_bot(
            account,
            ferryx_hub_proto::supervisor_home::DEFAULT_SUPERVISOR_ID,
        )
        .await
    }

    /// The stored maximum of bot `supervisor_id` for `account` (0 when none was seen).
    pub async fn max_for_bot(&self, account: &str, supervisor_id: &str) -> u64 {
        self.max
            .lock()
            .await
            .max
            .get(&(account.to_owned(), supervisor_id.to_owned()))
            .copied()
            .unwrap_or(0)
    }

    /// Admit one fenced request before it executes: a fence below the stored maximum is
    /// [`FenceRefusal::Stale`]; a higher one is stored (durably, when this ratchet has a path)
    /// before `Ok` is returned; an equal one passes unchanged. While the saved maximum is
    /// unreadable every fenced request is [`FenceRefusal::Unreadable`].
    pub async fn admit(&self, fence: &SupervisorFence) -> Result<(), FenceRefusal> {
        self.ratchet(fence, false).await
    }

    /// A lease holder's fence push (`POST supervisor/fence`, or this machine's own daemon):
    /// [`Self::admit`], except that an unreadable saved maximum is replaced by this fence,
    /// written durably, after which fenced requests are admitted again.
    pub async fn admit_push(&self, fence: &SupervisorFence) -> Result<(), FenceRefusal> {
        self.ratchet(fence, true).await
    }

    async fn ratchet(&self, fence: &SupervisorFence, push: bool) -> Result<(), FenceRefusal> {
        let account = fence.account.trim();
        if account.is_empty() {
            return Err(FenceRefusal::Invalid(
                "a supervisor fence names its account",
            ));
        }
        let key = (account.to_owned(), fence.supervisor_id.clone());
        let mut fences = self.max.lock().await;
        let rewrite = fences.unreadable.is_some();
        if let Some(why) = fences.unreadable.as_ref().filter(|_| !push) {
            return Err(FenceRefusal::Unreadable(why.clone()));
        }
        let current = fences.max.get(&key).copied().unwrap_or(0);
        if !rewrite {
            if fence.fence < current {
                return Err(FenceRefusal::Stale {
                    fence: fence.fence,
                    max: current,
                });
            }
            if fence.fence == current {
                return Ok(());
            }
        }
        let mut next = fences.max.clone();
        next.insert(key, fence.fence.max(current));
        if let Some(path) = self.path.clone() {
            let saved = PersistedFences::from_keys(&next);
            ferryx_foundation::blocking::run_blocking(move || {
                ferryx_foundation::remote_paths::write_private_json(&path, &saved)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
            .map_err(|error| FenceRefusal::NotPersisted(error.to_string()))?;
        }
        *fences = Fences {
            max: next,
            unreadable: None,
        };
        Ok(())
    }
}

/// What the sending side knows about its lease right now (the daemon lease client, plan
/// task 3, implements this).
pub trait SupervisorFenceSource: Send + Sync {
    /// The relay account user id the lease was issued for; `None` on an account-less or
    /// self-hosted install, whose requests stay unfenced (today's behavior).
    fn account(&self) -> Option<String>;
    /// Whether this machine holds the lease now, re-checked against both clocks.
    fn is_holder_now(&self) -> bool;
    /// Whether this machine may run supervisor work now without a confirmed lease (a
    /// Provisional hub after an offline single-machine boot); such sends go out unfenced.
    fn may_act_now(&self) -> bool {
        self.is_holder_now()
    }
    /// The fence of the lease this machine holds.
    fn current_fence(&self) -> u64;
    /// The supervisor bot whose lease this is: the one bot this machine hosts.
    fn supervisor_id(&self) -> String {
        default_supervisor_id()
    }
    /// An executing daemon refused this machine's fence: give the lease up now.
    fn stand_down(&self) {}
}

/// The fence one supervisor input is stamped with, asked right before the send. `Ok(None)`
/// without a source or account, and at fence 0 (unleased mode, a reset capability latch, a
/// Provisional hub): unfenced, today's behavior. [`FenceRefusal::NotHolder`] when the lease is
/// not held now, so nothing is sent.
pub fn stamp(
    source: Option<&dyn SupervisorFenceSource>,
) -> Result<Option<SupervisorFence>, FenceRefusal> {
    let Some(source) = source else {
        return Ok(None);
    };
    let Some(account) = source
        .account()
        .filter(|account| !account.trim().is_empty())
    else {
        return Ok(None);
    };
    let holder = source.is_holder_now();
    if !holder && !source.may_act_now() {
        return Err(FenceRefusal::NotHolder);
    }
    let fence = source.current_fence();
    if fence == 0 {
        return Ok(None);
    }
    if !holder {
        return Err(FenceRefusal::NotHolder);
    }
    Ok(Some(SupervisorFence {
        account,
        fence,
        supervisor_id: source.supervisor_id(),
    }))
}

/// The lease sources per supervisor bot, and the bot this daemon hosts (whose source stamps
/// this machine's own supervisor inputs).
#[derive(Default)]
struct Sources {
    hosted: Option<String>,
    by_bot: BTreeMap<String, Arc<dyn SupervisorFenceSource>>,
}

#[cfg(any(test, feature = "test-support"))]
fn installed() -> &'static RwLock<Sources> {
    // Per test thread: a hub another test closes does not remove this test's source.
    thread_local! {
        static SOURCE: &'static RwLock<Sources> = Box::leak(Box::default());
    }
    SOURCE.with(|source| *source)
}

#[cfg(not(any(test, feature = "test-support")))]
fn installed() -> &'static RwLock<Sources> {
    static SOURCE: std::sync::OnceLock<RwLock<Sources>> = std::sync::OnceLock::new();
    SOURCE.get_or_init(|| RwLock::new(Sources::default()))
}

/// Installs the lease source of the bot this daemon hosts, keyed by its
/// [`SupervisorFenceSource::supervisor_id`] (the daemon wires each lease client here); `None`
/// removes the hosted bot's source when its hub stops.
pub fn install_source(source: Option<Arc<dyn SupervisorFenceSource>>) {
    let mut sources = installed()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match source {
        Some(source) => {
            let bot = source.supervisor_id();
            sources.by_bot.insert(bot.clone(), source);
            sources.hosted = Some(bot);
        }
        None => {
            if let Some(bot) = sources.hosted.take() {
                sources.by_bot.remove(&bot);
            }
        }
    }
}

/// The lease source of bot `supervisor_id`, when this daemon holds a lease client for it.
pub fn source_for(supervisor_id: &str) -> Option<Arc<dyn SupervisorFenceSource>> {
    installed()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .by_bot
        .get(supervisor_id)
        .cloned()
}

/// The hosted bot's lease source.
pub fn hosted_source() -> Option<Arc<dyn SupervisorFenceSource>> {
    let sources = installed()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sources
        .hosted
        .as_ref()
        .and_then(|bot| sources.by_bot.get(bot))
        .cloned()
}

/// [`stamp`] against the hosted bot's installed source.
pub fn stamp_now() -> Result<Option<SupervisorFence>, FenceRefusal> {
    stamp(hosted_source().as_deref())
}

/// The fence a supervisor agent-control request is stamped with: only input (send, deliver,
/// answer, stop) is fenced; reads go out unstamped.
pub fn stamp_for(op: &crate::AgentControlOp) -> Result<Option<SupervisorFence>, FenceRefusal> {
    if op.is_input_mutation() {
        stamp_now()
    } else {
        Ok(None)
    }
}

/// Who sends an agent-control request to this machine's daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sender {
    /// The supervisor and the panes it works through: fenced by the lease ([`stamp_for`]).
    Supervisor,
    /// This computer's scheduler, for the pane of an agent job assigned to this computer. Such a
    /// job runs whether or not this computer holds the lease, so its input carries no supervisor
    /// fence: it is not the supervisor's, and a fence would only refuse it on a standby. The
    /// daemon admits a job pane without the lease only for a request its own process sent.
    ScheduledJob,
}

/// The fence a request from `sender` is stamped with.
pub fn stamp_as(
    sender: Sender,
    op: &crate::AgentControlOp,
) -> Result<Option<SupervisorFence>, FenceRefusal> {
    match sender {
        Sender::Supervisor => stamp_for(op),
        Sender::ScheduledJob => Ok(None),
    }
}

/// Stamp a supervisor input and admit it on `ratchet`, right before it is handed to the pane.
pub async fn admit_stamped_on(ratchet: &FenceRatchet) -> Result<(), FenceRefusal> {
    match stamp_now()? {
        Some(fence) => ratchet.admit(&fence).await,
        None => Ok(()),
    }
}

/// Wire code when an automated dispatch (such as usage-limit auto-resume) is cancelled because
/// human or foreign input reached the pane after the pause began.
pub const CANCELLED_BY_HUMAN_INPUT: &str = "CANCELLED_BY_HUMAN_INPUT";

/// Per-pane human-input fence for automated dispatches (e.g. usage-limit auto-resume).
///
/// Captures the pane's input watermark (`paused_at_seq`) when an automated hold begins. Before
/// the automated resume types any byte into the pane, [`Self::check`] proves that no human or
/// foreign input arrived in `session_id` after `paused_at_seq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HumanInputFence {
    pub session_id: String,
    pub paused_at_seq: u64,
}

/// Why an automated send gated by [`HumanInputFence`] was refused before typing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HumanInputFenceError {
    #[error(
        "{CANCELLED_BY_HUMAN_INPUT}: human or foreign input arrived in session {session_id} after sequence {paused_at_seq} (current {current_seq})"
    )]
    HumanInputObserved {
        session_id: String,
        paused_at_seq: u64,
        current_seq: u64,
    },
    #[error("{}", .0.message())]
    SupervisorFence(FenceRefusal),
}

impl From<FenceRefusal> for HumanInputFenceError {
    fn from(refusal: FenceRefusal) -> Self {
        Self::SupervisorFence(refusal)
    }
}

impl HumanInputFenceError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::HumanInputObserved { .. } => CANCELLED_BY_HUMAN_INPUT,
            Self::SupervisorFence(refusal) => refusal.code(),
        }
    }
}

impl HumanInputFence {
    /// Captures the current input watermark of `bus` for `session_id`.
    pub fn capture(bus: &crate::events::AgentEventBus, session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            paused_at_seq: bus.input_cursor(),
        }
    }

    /// Constructs a fence from an already-recorded `paused_at_seq` watermark.
    pub fn at(session_id: impl Into<String>, paused_at_seq: u64) -> Self {
        Self {
            session_id: session_id.into(),
            paused_at_seq,
        }
    }

    /// Verifies that no human or foreign input (other than `request_id` itself) reached
    /// `self.session_id` after `self.paused_at_seq`.
    pub fn check(
        &self,
        bus: &crate::events::AgentEventBus,
        request_id: &str,
    ) -> Result<(), HumanInputFenceError> {
        if bus.foreign_input_since(&self.session_id, self.paused_at_seq, request_id) {
            return Err(HumanInputFenceError::HumanInputObserved {
                session_id: self.session_id.clone(),
                paused_at_seq: self.paused_at_seq,
                current_seq: bus.latest_human_input_seq(&self.session_id, Some(request_id)),
            });
        }
        Ok(())
    }

    /// Enforces both the per-pane human-input fence and the supervisor lease [`FenceRatchet`]
    /// immediately before typing an automated resume into the pane.
    pub async fn admit_automated_send(
        &self,
        bus: &crate::events::AgentEventBus,
        ratchet: &FenceRatchet,
        request_id: &str,
    ) -> Result<(), HumanInputFenceError> {
        self.check(bus, request_id)?;
        admit_stamped_on(ratchet).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fence(account: &str, fence: u64) -> SupervisorFence {
        SupervisorFence::new(account, fence)
    }

    #[tokio::test]
    async fn a_lower_fence_is_refused_and_an_equal_or_higher_one_passes() {
        let ratchet = FenceRatchet::load(None);
        ratchet.admit(&fence("user-1", 2)).await.unwrap();
        assert_eq!(
            ratchet.admit(&fence("user-1", 1)).await,
            Err(FenceRefusal::Stale { fence: 1, max: 2 })
        );
        ratchet.admit(&fence("user-1", 2)).await.unwrap();
        ratchet.admit(&fence("user-1", 3)).await.unwrap();
        assert_eq!(ratchet.max_for("user-1").await, 3);
        // Another account has its own maximum.
        ratchet.admit(&fence("user-2", 1)).await.unwrap();
    }

    #[tokio::test]
    async fn the_maximum_survives_a_reload_and_the_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SUPERVISOR_FENCE_FILE);
        FenceRatchet::load(Some(path.clone()))
            .admit(&fence("user-1", 7))
            .await
            .unwrap();
        let reloaded = FenceRatchet::load(Some(path.clone()));
        assert_eq!(reloaded.max_for("user-1").await, 7);
        assert_eq!(
            reloaded.admit(&fence("user-1", 6)).await,
            Err(FenceRefusal::Stale { fence: 6, max: 7 })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    /// A lease whose deadline is measured on a wall clock that already passed it, with no tick
    /// since: the source answers from the clocks at the call, not from its last tick.
    struct PastDeadline {
        deadline: std::time::SystemTime,
    }

    impl SupervisorFenceSource for PastDeadline {
        fn account(&self) -> Option<String> {
            Some("user-1".into())
        }
        fn is_holder_now(&self) -> bool {
            std::time::SystemTime::now() < self.deadline
        }
        fn current_fence(&self) -> u64 {
            5
        }
    }

    struct Unleased;

    impl SupervisorFenceSource for Unleased {
        fn account(&self) -> Option<String> {
            None
        }
        fn is_holder_now(&self) -> bool {
            true
        }
        fn current_fence(&self) -> u64 {
            0
        }
    }

    #[test]
    fn a_send_is_refused_unless_the_lease_is_held_now() {
        let expired = PastDeadline {
            deadline: std::time::SystemTime::now() - std::time::Duration::from_secs(1),
        };
        assert_eq!(
            stamp(Some(&expired as &dyn SupervisorFenceSource)),
            Err(FenceRefusal::NotHolder)
        );
        let held = PastDeadline {
            deadline: std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
        };
        assert_eq!(
            stamp(Some(&held as &dyn SupervisorFenceSource)),
            Ok(Some(fence("user-1", 5)))
        );
        assert_eq!(
            stamp(Some(&Unleased as &dyn SupervisorFenceSource)),
            Ok(None)
        );
        assert_eq!(stamp(None), Ok(None));
        assert_eq!(FenceRefusal::NotHolder.code(), SUPERVISOR_NOT_HOLDER);
        assert_ne!(FenceRefusal::NotHolder.code(), STALE_SUPERVISOR_FENCE);
    }

    /// A scheduled job's input goes out without the supervisor fence on a computer that does not
    /// hold the lease, where the supervisor's own input is refused.
    #[test]
    fn a_scheduled_job_is_not_fenced_and_the_supervisor_still_is() {
        install_source(Some(Arc::new(PastDeadline {
            deadline: std::time::SystemTime::now() - std::time::Duration::from_secs(1),
        })));
        let stop = crate::AgentControlOp::Stop {
            session_id: "job-pane".into(),
            request_id: Some("run-1:stop".into()),
        };
        assert_eq!(
            stamp_as(Sender::Supervisor, &stop),
            Err(FenceRefusal::NotHolder)
        );
        assert_eq!(stamp_as(Sender::ScheduledJob, &stop), Ok(None));
        install_source(None);
    }

    /// An enrolled source at fence 0: holder in unleased mode (a reset capability latch), or a
    /// Provisional hub that may act without a confirmed lease.
    struct FenceZero {
        holder: bool,
    }

    impl SupervisorFenceSource for FenceZero {
        fn account(&self) -> Option<String> {
            Some("user-1".into())
        }
        fn is_holder_now(&self) -> bool {
            self.holder
        }
        fn may_act_now(&self) -> bool {
            true
        }
        fn current_fence(&self) -> u64 {
            0
        }
    }

    #[test]
    fn fence_zero_and_provisional_sends_go_out_unfenced() {
        let unleased = FenceZero { holder: true };
        assert_eq!(
            stamp(Some(&unleased as &dyn SupervisorFenceSource)),
            Ok(None)
        );
        let provisional = FenceZero { holder: false };
        assert_eq!(
            stamp(Some(&provisional as &dyn SupervisorFenceSource)),
            Ok(None)
        );
    }

    #[tokio::test]
    async fn an_unreadable_fence_file_refuses_fenced_requests_until_a_push_rewrites_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SUPERVISOR_FENCE_FILE);
        std::fs::write(&path, b"{ not json").unwrap();
        let ratchet = FenceRatchet::load(Some(path.clone()));
        let refused = ratchet.admit(&fence("user-1", 1)).await.unwrap_err();
        assert!(
            matches!(refused, FenceRefusal::Unreadable(_)),
            "{refused:?}"
        );
        assert_eq!(refused.code(), SUPERVISOR_FENCE_UNAVAILABLE);
        // Not reset to zero: a high fence is refused too.
        assert!(ratchet.admit(&fence("user-1", 99)).await.is_err());

        ratchet.admit_push(&fence("user-1", 5)).await.unwrap();
        assert_eq!(ratchet.max_for("user-1").await, 5);
        ratchet.admit(&fence("user-1", 5)).await.unwrap();
        assert_eq!(
            ratchet.admit(&fence("user-1", 4)).await,
            Err(FenceRefusal::Stale { fence: 4, max: 5 })
        );
        assert_eq!(
            FenceRatchet::load(Some(path)).max_for("user-1").await,
            5,
            "the file was rewritten"
        );
    }

    /// Each bot has its own fence sequence: a low `work` fence is not stale against a high
    /// `default` one on the same account, and the reverse.
    #[tokio::test]
    async fn each_bot_ratchets_its_own_maximum() {
        let ratchet = FenceRatchet::load(None);
        ratchet.admit(&fence("acct", 50)).await.unwrap();
        ratchet
            .admit(&fence("acct", 3).for_bot("work"))
            .await
            .unwrap();
        assert_eq!(
            ratchet.admit(&fence("acct", 2).for_bot("work")).await,
            Err(FenceRefusal::Stale { fence: 2, max: 3 })
        );
        assert_eq!(
            ratchet.admit(&fence("acct", 49)).await,
            Err(FenceRefusal::Stale { fence: 49, max: 50 })
        );
        assert_eq!(ratchet.max_for("acct").await, 50);
        assert_eq!(ratchet.max_for_bot("acct", "work").await, 3);
        assert_eq!(ratchet.max_for_bot("acct", "other").await, 0);
    }

    /// stale_state: a `supervisor-fence.json` written by an older daemon (account-only keys)
    /// is the `default` bot's maximum; other bots start from zero, and the rewrite keeps the
    /// legacy map so a rolled-back daemon still ratchets `default`.
    #[tokio::test]
    async fn a_legacy_account_only_fence_file_is_the_default_bots_maximum() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SUPERVISOR_FENCE_FILE);
        std::fs::write(&path, br#"{"maxFence":{"acct":7}}"#).unwrap();
        let ratchet = FenceRatchet::load(Some(path.clone()));
        assert_eq!(ratchet.max_for_bot("acct", "default").await, 7);
        assert_eq!(ratchet.max_for_bot("acct", "work").await, 0);
        assert_eq!(
            ratchet.admit(&fence("acct", 6)).await,
            Err(FenceRefusal::Stale { fence: 6, max: 7 })
        );
        ratchet
            .admit(&fence("acct", 1).for_bot("work"))
            .await
            .unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved,
            serde_json::json!({
                "maxFence": { "acct": 7 },
                "maxFenceByBot": { "acct": { "work": 1 } },
            })
        );
        let reloaded = FenceRatchet::load(Some(path));
        assert_eq!(reloaded.max_for("acct").await, 7);
        assert_eq!(reloaded.max_for_bot("acct", "work").await, 1);
    }

    struct BotSource(&'static str);

    impl SupervisorFenceSource for BotSource {
        fn account(&self) -> Option<String> {
            Some("acct".into())
        }
        fn is_holder_now(&self) -> bool {
            true
        }
        fn current_fence(&self) -> u64 {
            9
        }
        fn supervisor_id(&self) -> String {
            self.0.into()
        }
    }

    #[test]
    fn a_stamp_names_the_hosted_bot() {
        assert_eq!(
            stamp(Some(&BotSource("work") as &dyn SupervisorFenceSource)),
            Ok(Some(fence("acct", 9).for_bot("work")))
        );
        assert_eq!(
            wire(Some(fence("acct", 9).for_bot("work"))),
            (Some(9), Some("acct".into()), Some("work".into()))
        );
    }

    #[tokio::test]
    async fn human_input_fence_cancels_on_same_pane_typing_and_ignores_other_panes() {
        install_source(None);
        let bus = crate::events::AgentEventBus::new(32);
        let ratchet = FenceRatchet::load(None);
        // Prior input before pause is below the fence watermark.
        bus.note_input("pane-a", None);
        let fence = HumanInputFence::capture(&bus, "pane-a");

        // Typing into a sibling pane never trips pane-a's fence.
        bus.note_input("pane-b", None);
        assert_eq!(fence.check(&bus, "auto-resume:pane-a:100:1"), Ok(()));
        assert_eq!(
            fence
                .admit_automated_send(&bus, &ratchet, "auto-resume:pane-a:100:1")
                .await,
            Ok(())
        );

        // The automated send's own request_id is idempotent and does not self-cancel.
        bus.note_input("pane-a", Some("auto-resume:pane-a:100:1"));
        assert_eq!(fence.check(&bus, "auto-resume:pane-a:100:1"), Ok(()));

        // Raw human typing into pane-a trips the fence immediately.
        bus.note_input("pane-a", None);
        let err = fence
            .admit_automated_send(&bus, &ratchet, "auto-resume:pane-a:100:1")
            .await
            .unwrap_err();
        assert_eq!(err.code(), CANCELLED_BY_HUMAN_INPUT);
        assert!(matches!(
            err,
            HumanInputFenceError::HumanInputObserved {
                ref session_id,
                paused_at_seq: 1,
                current_seq,
            } if session_id == "pane-a" && current_seq > 1
        ));
    }

    #[tokio::test]
    async fn human_input_fence_also_enforces_supervisor_ratchet() {
        let bus = crate::events::AgentEventBus::new(32);
        let ratchet = FenceRatchet::load(None);
        ratchet.admit(&fence("acct", 12)).await.unwrap();
        install_source(Some(Arc::new(BotSource("default"))));

        let hf = HumanInputFence::capture(&bus, "pane-a");
        let err = hf
            .admit_automated_send(&bus, &ratchet, "auto-resume:pane-a:200:0")
            .await
            .unwrap_err();
        assert_eq!(err.code(), STALE_SUPERVISOR_FENCE);
        install_source(None);
    }
}
