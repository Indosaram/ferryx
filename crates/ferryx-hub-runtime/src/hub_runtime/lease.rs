use super::*;

/// The supervisor lease as the hub start gate sees it. `None` (no lease client) is today's
/// unleased behaviour: every start runs.
#[async_trait]
pub trait LeaseGate: Send + Sync {
    /// Holder or Provisional, re-checked against both clocks now.
    fn allows_hub(&self) -> bool;
    fn current_role(&self) -> crate::daemon::supervisor_lease_role::Role;
    /// One non-forced acquire; the role once it settled, `None` when the client ended.
    async fn try_acquire(&self) -> Option<crate::daemon::supervisor_lease_role::Role>;
    /// Holder-now check for side effects (chat sends, goal settles); Provisional counts.
    fn may_act_now(&self) -> bool {
        self.allows_hub()
    }
    /// What is left of the previous holder's lease (+5s) after a takeover; Slack waits it out.
    fn takeover_wait(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
    /// Seconds left on the held grant; 0 without an expiring grant.
    fn lease_expires_in(&self) -> u64 {
        0
    }
    /// How long a standby has known no holder; `None` while it knows one or runs the hub.
    fn no_holder_for(&self) -> Option<std::time::Duration> {
        None
    }
    /// Whether this machine reports to the owner that no machine holds the lease (status
    /// problem and start self-check line). A lease client answers its own alert, which knows
    /// the owner's stop and the reporter order; by default, a no-holder span past
    /// [`NO_HOLDER_ALERT_AFTER`].
    ///
    /// [`NO_HOLDER_ALERT_AFTER`]: crate::daemon::supervisor_lease_client::NO_HOLDER_ALERT_AFTER
    fn no_holder_alert(&self) -> bool {
        self.no_holder_for().is_some_and(|none| {
            none > crate::daemon::supervisor_lease_client::NO_HOLDER_ALERT_AFTER
        })
    }
    /// The relay's anchor of the current span without a holder (see
    /// [`crate::daemon::supervisor_lease_client::SupervisorLeaseState::no_holder_span`]).
    fn no_holder_span(&self) -> Option<(u64, u64)> {
        None
    }
    /// Whether the start self-check may record an outcome from this lease view now (see
    /// [`crate::daemon::supervisor_lease_client::SupervisorLeaseState::view_settled`]).
    fn view_settled(&self) -> bool {
        true
    }
    /// The relay's newest list of account machines that speak the lease protocol.
    fn lease_peers(&self) -> Option<crate::daemon::supervisor_lease_client::LeasePeers> {
        None
    }
    /// The grant held right now, carried into a client rebound to a replaced relay.
    fn live_grant(&self) -> Option<crate::daemon::supervisor_lease_client::LiveGrant> {
        None
    }
    /// Why no relay can arbitrate the lease (code, message), reported as a status problem;
    /// `None` with a lease client or while the boot wait still expects the relay client.
    fn unavailable(&self) -> Option<(&'static str, &'static str)> {
        None
    }
}

/// Status code: an enrolled machine whose remote gateway mode is not Relay has no relay to
/// arbitrate its lease (status problem "lease unavailable: relay mode off").
pub const LEASE_RELAY_MODE_OFF: &str = "RELAY_MODE_OFF";

/// Status code: the gateway mode is Relay, but the boot wait passed and no relay client was
/// published (the remote gateway is not running, e.g. its port is held by another process),
/// so nothing can arbitrate the lease.
pub const LEASE_RELAY_CLIENT_MISSING: &str = "RELAY_CLIENT_MISSING";

impl PendingLease {
    pub fn new(
        persisted: &crate::daemon::supervisor_lease_role::PersistedLease,
        relay_mode_off: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        Self {
            unreachable_role: crate::daemon::supervisor_lease_role::boot_unreachable_role(
                persisted,
            ),
            provisional: std::sync::atomic::AtomicBool::new(false),
            boot_wait_passed: std::sync::atomic::AtomicBool::new(false),
            relay_mode_off,
            blocked: None,
        }
    }

    /// A pending lease that never runs a generation, not even provisionally: this machine
    /// leases no bot, or its bot cannot be leased without an account. `why` is its status.
    pub fn blocked(
        why: Option<(&'static str, &'static str)>,
        relay_mode_off: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        Self {
            unreachable_role: crate::daemon::supervisor_lease_role::Role::standby_unknown(),
            blocked: why,
            ..Self::new(
                &crate::daemon::supervisor_lease_role::PersistedLease::default(),
                relay_mode_off,
            )
        }
    }

    /// The boot wait passed without a relay client: applies the provisional rule. True when
    /// this machine may now run the hub provisionally.
    pub fn relay_unreachable(&self) -> bool {
        let provisional = self.blocked.is_none()
            && self.unreachable_role == crate::daemon::supervisor_lease_role::Role::Provisional;
        self.boot_wait_passed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.provisional
            .store(provisional, std::sync::atomic::Ordering::SeqCst);
        provisional
    }

    fn waited_past_boot(&self) -> bool {
        self.boot_wait_passed
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl LeaseGate for PendingLease {
    fn allows_hub(&self) -> bool {
        self.provisional.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn current_role(&self) -> crate::daemon::supervisor_lease_role::Role {
        if self.allows_hub() {
            crate::daemon::supervisor_lease_role::Role::Provisional
        } else {
            crate::daemon::supervisor_lease_role::Role::standby_unknown()
        }
    }

    /// No relay to ask: the role stays what the provisional rule gave.
    async fn try_acquire(&self) -> Option<crate::daemon::supervisor_lease_role::Role> {
        Some(self.current_role())
    }

    fn unavailable(&self) -> Option<(&'static str, &'static str)> {
        if let Some(blocked) = self.blocked {
            return Some(blocked);
        }
        if (self.relay_mode_off)() {
            return Some((LEASE_RELAY_MODE_OFF, "relay mode off"));
        }
        if !self.waited_past_boot() {
            return None;
        }
        Some((
            LEASE_RELAY_CLIENT_MISSING,
            "relay mode on, but no relay client (remote gateway not running)",
        ))
    }
}

/// The one supervisor bot this daemon hosts (plan per-supervisor-lease D14), read from
/// `~/.ferryx/supervisors.json` at boot. The lease client, the boot pending lease, the role
/// latch and the standby state all belong to this bot alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedBot {
    /// The bot this machine leases (a missing file hosts `default`, today's behaviour).
    Bot(ferryx_hub::supervisor_home::SupervisorId),
    /// `hostedBot: null` (`unhost`): this machine leases no bot and runs no generation.
    Unhosted,
    /// The file cannot be used (its error code). Nothing is leased rather than competing for
    /// `default` by mistake.
    Unreadable(&'static str),
}

impl HostedBot {
    pub fn bot(&self) -> Option<&ferryx_hub::supervisor_home::SupervisorId> {
        match self {
            Self::Bot(bot) => Some(bot),
            Self::Unhosted | Self::Unreadable(_) => None,
        }
    }

    /// Why this machine leases no bot (status code and message); `None` while it hosts one.
    fn not_leased(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Bot(_) => None,
            Self::Unhosted => Some((
                SUPERVISOR_NOT_HOSTED,
                "this machine hosts no supervisor bot (ferryx-cli supervisor bots host <id>)",
            )),
            Self::Unreadable(code) => Some((
                code,
                "~/.ferryx/supervisors.json cannot be used, so this machine leases no supervisor bot",
            )),
        }
    }
}

const ACCOUNT_REQUIRED_MESSAGE: &str =
    "a supervisor bot other than default needs this machine enrolled in an account";

/// Status code of a machine that hosts no supervisor bot: it follows no lease.
pub const SUPERVISOR_NOT_HOSTED: &str = ferryx_hub::holder::SUPERVISOR_NOT_HOSTED;

/// Shared holder-lookup cache for foreign bot routing and `SUPERVISOR_NOT_HOSTED` details (D18).
pub static HOLDER_LOOKUP: std::sync::LazyLock<
    crate::daemon::supervisor_lease_client::HolderLookup,
> = std::sync::LazyLock::new(crate::daemon::supervisor_lease_client::HolderLookup::new);

/// Whether an omitted `supervisorId` means this machine's hosted bot or `default`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbsentBot {
    /// Local entry points (`DaemonRequest`, IPC, device HTTP routes): absent = hosted bot.
    Hosted,
    /// Paired peer routes (`/api/v1/supervisor/peer/*`): absent = `default` (D1, D18).
    Default,
}

/// The bot this machine hosts, as the last boot or `host`/`unhost` read it. `None` (before any
/// read) acts as `default` so tests and pre-boot callers keep the default bot path; `Some(Unhosted)`
/// and `Some(Unreadable(_))` are distinct from `default` so foreign-bot checks refuse every id.
#[cfg(not(any(test, feature = "test-support")))]
static HOSTED_BOT: std::sync::RwLock<Option<HostedBot>> = std::sync::RwLock::new(None);
#[cfg(not(any(test, feature = "test-support")))]
static HOSTED_BOTS: std::sync::RwLock<Option<Vec<ferryx_hub::supervisor_home::SupervisorId>>> =
    std::sync::RwLock::new(None);

// Unit tests run on their own thread (and their current-thread runtime), so a test never sees
// another test's bot, and a panicking test leaves nothing behind.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static HOSTED_BOT: std::cell::RefCell<Option<HostedBot>> =
        const { std::cell::RefCell::new(None) };
    static HOSTED_BOTS: std::cell::RefCell<Option<Vec<ferryx_hub::supervisor_home::SupervisorId>>> =
        const { std::cell::RefCell::new(None) };
}

fn with_hosted<T>(use_slot: impl FnOnce(&mut Option<HostedBot>) -> T) -> T {
    #[cfg(not(any(test, feature = "test-support")))]
    return use_slot(&mut HOSTED_BOT.write().unwrap_or_else(|e| e.into_inner()));
    #[cfg(any(test, feature = "test-support"))]
    return HOSTED_BOT.with(|slot| use_slot(&mut slot.borrow_mut()));
}

fn with_hosted_bots<T>(
    use_slot: impl FnOnce(&mut Option<Vec<ferryx_hub::supervisor_home::SupervisorId>>) -> T,
) -> T {
    #[cfg(not(any(test, feature = "test-support")))]
    return use_slot(&mut HOSTED_BOTS.write().unwrap_or_else(|e| e.into_inner()));
    #[cfg(any(test, feature = "test-support"))]
    return HOSTED_BOTS.with(|slot| use_slot(&mut slot.borrow_mut()));
}

/// The full [`HostedBot`] state (`default` before any read).
pub fn hosted_state() -> HostedBot {
    with_hosted(|slot| slot.clone())
        .unwrap_or_else(|| HostedBot::Bot(ferryx_hub::supervisor_home::SupervisorId::default()))
}

/// Every supervisor bot currently hosted on this machine (1..N for multi-bot hosts, empty when
/// unhosted or unreadable, `[default]` before any read).
pub fn hosted_bots() -> Vec<ferryx_hub::supervisor_home::SupervisorId> {
    if let Some(bots) = with_hosted_bots(|slot| slot.clone()) {
        return bots;
    }
    hosted_state().bot().cloned().into_iter().collect()
}

/// True when `bot` is declared in this machine's hosted bot set (`supervisors.json`, used for
/// relay hosting reports and local delete protection).
pub fn is_bot_hosted(bot: &ferryx_hub::supervisor_home::SupervisorId) -> bool {
    match hosted_state() {
        HostedBot::Bot(primary) => primary == *bot || hosted_bots().contains(bot),
        HostedBot::Unhosted | HostedBot::Unreadable(_) => false,
    }
}

/// True when `bot` is backed by an opened, isolated runtime in this daemon process.
/// Until per-bot isolated `Hub`/`SqlitePool`/`MemoryStore`/`Generation` lookup is wired for
/// secondary bots, only the active primary bot is served so secondary bot requests fail closed
/// instead of reading or mutating the primary bot's database.
pub fn is_bot_served(bot: &ferryx_hub::supervisor_home::SupervisorId) -> bool {
    hosted_state().bot() == Some(bot)
}

/// Updates the daemon's hosted bot state (and the hub env active bot outside unit tests).
pub fn set_hosted_state(hosted: HostedBot) {
    let bots: Vec<_> = hosted.bot().cloned().into_iter().collect();
    set_hosted_bots_state(hosted, bots);
}

/// Updates both the primary [`HostedBot`] state and the full multi-bot hosted list.
pub fn set_hosted_bots_state(
    hosted: HostedBot,
    bots: Vec<ferryx_hub::supervisor_home::SupervisorId>,
) {
    // First, so no bot is ever served whose tokens the gate takes for an unenrolled machine's.
    super::chat_tokens::install_enrollment();
    #[cfg(not(any(test, feature = "test-support")))]
    match hosted.bot() {
        Some(bot) => ferryx_hub::hub_env::set_active_bot(bot.clone()),
        // Its hub closed: nothing it left in this process reaches the next one.
        None => ferryx_hub::running_bot::leave(),
    }
    with_hosted_bots(|slot| *slot = Some(bots));
    with_hosted(|slot| *slot = Some(hosted));
}

/// Serializes unit tests that share the holder cache and the hub slots.
#[cfg(any(test, feature = "test-support"))]
pub static HOSTED_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Temporarily overrides [`HOSTED_BOT`] on the current process (hold [`HOSTED_TEST_LOCK`]
/// while active). Returns the previous slot value to restore.
#[cfg(any(test, feature = "test-support"))]
pub fn set_hosted_state_for_test(next: Option<HostedBot>) -> Option<HostedBot> {
    let bots = next
        .as_ref()
        .map(|h| h.bot().cloned().into_iter().collect());
    with_hosted_bots(|slot| *slot = bots);
    with_hosted(|slot| std::mem::replace(slot, next))
}

/// The bot a request was admitted for, else [`hosted_bot`], for per-bot paths that only run for
/// a hosted hub: `default` when no bot is named or `supervisors.json` was not read yet.
pub fn hosted_bot_or_default() -> ferryx_hub::supervisor_home::SupervisorId {
    admitted_bot().or_else(hosted_bot).unwrap_or_default()
}

/// The bot this daemon hosts; `None` until boot read `supervisors.json`, when the machine
/// hosts no bot (`Unhosted`), or when `supervisors.json` cannot be read (`Unreadable`).
/// A missing `supervisors.json` resolves to `Some("default")`.
pub fn hosted_bot() -> Option<ferryx_hub::supervisor_home::SupervisorId> {
    with_hosted(|slot| slot.as_ref().and_then(HostedBot::bot).cloned())
}

/// Builds a 409 `SUPERVISOR_NOT_HOSTED` refusal preserving any cached holder details for
/// `requested` (D15, D18).
pub fn not_hosted_failure(
    requested: &ferryx_hub::supervisor_home::SupervisorId,
    hosted: &HostedBot,
) -> ferryx_hub::supervisor::request::RequestFailure {
    let message = match hosted {
        HostedBot::Bot(active) => {
            format!("this machine hosts supervisor bot '{active}', not '{requested}'")
        }
        HostedBot::Unhosted => {
            format!("this machine hosts no supervisor bot (requested '{requested}')")
        }
        HostedBot::Unreadable(code) => format!(
            "this machine's supervisors.json cannot be used ({code}); requested '{requested}'"
        ),
    };
    let mut failure =
        ferryx_hub::supervisor::request::RequestFailure::new(SUPERVISOR_NOT_HOSTED, message);
    if let Some(holder) = HOLDER_LOOKUP.cached(requested) {
        failure.holder = Some((Some(holder.machine_id), holder.label));
    }
    failure
}

/// Parses and verifies `raw` against the bot this machine hosts (D15, D18, D20).
/// Malformed ids are 400 `SUPERVISOR_ID_INVALID`; any id other than the hosted bot is 409
/// `SUPERVISOR_NOT_HOSTED` preserving any cached holder details.
pub fn require_hosted_bot(
    raw: Option<&str>,
    absent: AbsentBot,
) -> Result<
    ferryx_hub::supervisor_home::SupervisorId,
    ferryx_hub::supervisor::request::RequestFailure,
> {
    let hosted = hosted_state();
    require_hosted_bot_against(&hosted, raw, absent)
}

/// Same check as [`require_hosted_bot`] against an explicit [`HostedBot`] (unit-test seam).
pub fn require_hosted_bot_against(
    hosted: &HostedBot,
    raw: Option<&str>,
    absent: AbsentBot,
) -> Result<
    ferryx_hub::supervisor_home::SupervisorId,
    ferryx_hub::supervisor::request::RequestFailure,
> {
    let requested = match raw {
        Some(raw) => ferryx_hub::supervisor_home::SupervisorId::parse(raw).map_err(|error| {
            ferryx_hub::supervisor::request::RequestFailure::new(
                ferryx_hub::supervisor_home::InvalidSupervisorId::CODE,
                error.to_string(),
            )
        })?,
        None => match absent {
            AbsentBot::Hosted => hosted.bot().cloned().unwrap_or_default(),
            AbsentBot::Default => ferryx_hub::supervisor_home::SupervisorId::default(),
        },
    };
    match hosted {
        HostedBot::Bot(active) if active == &requested => Ok(requested),
        _ => Err(not_hosted_failure(&requested, hosted)),
    }
}

/// The bot one request was admitted for, and the refusal once that bot stopped being hosted.
#[derive(Default)]
struct Admission {
    bot: Option<ferryx_hub::supervisor_home::SupervisorId>,
    refused: Option<ferryx_hub::supervisor::request::RequestFailure>,
    /// Set by an operation once it committed: its answer then stands even if the bot is
    /// switched away, so the caller does not run it again.
    committed: bool,
}

tokio::task_local! {
    static ADMISSION: std::cell::RefCell<Admission>;
}

/// Runs a transport's request handling so [`require_hosted_bot_async`] binds the admitted bot
/// to it. The hub is reached only through `supervisor_view`, which compares that bot again, so a
/// request that waited across a switch never reaches the new bot's hub.
pub async fn with_admission<F: std::future::Future>(request: F) -> F::Output {
    ADMISSION.scope(Default::default(), request).await
}

/// The bot this request is bound to.
pub fn admitted_bot() -> Option<ferryx_hub::supervisor_home::SupervisorId> {
    ADMISSION
        .try_with(|slot| slot.borrow().bot.clone())
        .ok()
        .flatten()
}

/// Continues a request's admission in a task it spawned (task locals do not follow a spawn).
/// Returns the output and the refusal that replaces it (see [`admission_override`]).
pub async fn with_admitted<F: std::future::Future>(
    bot: Option<ferryx_hub::supervisor_home::SupervisorId>,
    work: F,
) -> (
    F::Output,
    Option<ferryx_hub::supervisor::request::RequestFailure>,
) {
    let admission = Admission {
        bot,
        ..Admission::default()
    };
    ADMISSION
        .scope(std::cell::RefCell::new(admission), async {
            let output = work.await;
            (output, admission_override())
        })
        .await
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static SWITCH_AT: std::cell::RefCell<Option<(&'static str, HostedBot)>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes the hosted bot change when execution next reaches `point`, as a concurrent switch would.
#[cfg(any(test, feature = "test-support"))]
pub fn switch_at(point: &'static str, next: HostedBot) {
    SWITCH_AT.with(|slot| *slot.borrow_mut() = Some((point, next)));
}

pub fn switch_point(point: &str) {
    #[cfg(not(any(test, feature = "test-support")))]
    let _only_tests_switch_here = point;
    #[cfg(any(test, feature = "test-support"))]
    if let Some((_, next)) =
        SWITCH_AT.with(|slot| slot.borrow_mut().take_if(|(armed, _)| *armed == point))
    {
        set_hosted_state(next);
    }
}

/// Forgets the previous request's bot on a connection that serves several.
pub fn reset_admission() {
    let _outside_a_request = ADMISSION.try_with(|slot| *slot.borrow_mut() = Admission::default());
}

fn bind_admitted(bot: &ferryx_hub::supervisor_home::SupervisorId) {
    let _outside_a_request = ADMISSION.try_with(|slot| {
        slot.borrow_mut().bot.get_or_insert_with(|| bot.clone());
    });
}

/// False once the bot this request was admitted for is no longer hosted; records the refusal.
/// A read calls this after its last await, so a switch during the read refuses it.
pub fn admitted_is_hosted() -> bool {
    ADMISSION
        .try_with(|slot| {
            let mut admission = slot.borrow_mut();
            let Some(bot) = admission.bot.clone() else {
                return true;
            };
            if is_bot_served(&bot) {
                return true;
            }
            let hosted = hosted_state();
            admission.refused = Some(not_hosted_failure(&bot, &hosted));
            false
        })
        .unwrap_or(true)
}

/// The `SUPERVISOR_NOT_HOSTED` a transport answers when this request lost its bot.
pub fn admission_refusal() -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    ADMISSION
        .try_with(|slot| slot.borrow().refused.clone())
        .ok()
        .flatten()
}

/// Marks the current request's change as committed.
pub fn mark_committed() {
    let _outside_a_request = ADMISSION.try_with(|slot| slot.borrow_mut().committed = true);
}

/// Marks the current request as committed, unless `answer` says the operation changed nothing.
pub fn mark_changed(answer: &Value) {
    if ["recorded", "discarded", "deleted", "cancelled"]
        .iter()
        .all(|field| answer[*field] != false)
    {
        mark_committed();
    }
}

/// The refusal a transport answers instead of this request's response: any recorded refusal,
/// unless the request committed a change.
pub fn admission_override() -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    ADMISSION
        .try_with(|slot| {
            let admission = slot.borrow();
            admission.refused.clone().filter(|_| !admission.committed)
        })
        .ok()
        .flatten()
}

/// Async entry-point guard: like [`require_hosted_bot`], and when `SUPERVISOR_NOT_HOSTED` has
/// no cached holder details yet and `remote` holds a relay client, looks up the foreign bot's
/// holder on the relay so the 409 response preserves holder details (D15, D18).
pub async fn require_hosted_bot_async(
    remote: Option<&RemoteGatewayState>,
    raw: Option<&str>,
    absent: AbsentBot,
) -> Result<
    ferryx_hub::supervisor_home::SupervisorId,
    ferryx_hub::supervisor::request::RequestFailure,
> {
    // A request already bound to a bot (re-admitted deeper down) never moves to another one.
    if !admitted_is_hosted() {
        if let Some(failure) = admission_refusal() {
            return Err(failure);
        }
    }
    let mut failure = match require_hosted_bot(raw, absent) {
        Ok(bot) => {
            bind_admitted(&bot);
            switch_point("admitted");
            return Ok(bot);
        }
        Err(failure) => failure,
    };
    if failure.code != SUPERVISOR_NOT_HOSTED || failure.holder.is_some() {
        return Err(failure);
    }
    let Some(relay) = remote.and_then(|state| state.relay_client.read().clone()) else {
        return Err(failure);
    };
    let requested = match raw {
        Some(raw) => match ferryx_hub::supervisor_home::SupervisorId::parse(raw) {
            Ok(id) => id,
            Err(_) => return Err(failure),
        },
        None => ferryx_hub::supervisor_home::SupervisorId::default(),
    };
    if let Ok(Ok(Some(holder))) = tokio::time::timeout(
        std::time::Duration::from_millis(800),
        HOLDER_LOOKUP.holder(&relay, &requested),
    )
    .await
    {
        failure.holder = Some((Some(holder.machine_id), holder.label));
    }
    Err(failure)
}

/// Reads the hosted bot from `<home>/.ferryx/supervisors.json` (blocking file I/O). No home
/// directory hosts `default`, as a missing file does.
pub fn read_hosted_bot_in(home: Option<&std::path::Path>) -> HostedBot {
    read_hosted_bots_and_primary_in(home).0
}

pub fn read_hosted_bots_and_primary_in(
    home: Option<&std::path::Path>,
) -> (HostedBot, Vec<ferryx_hub::supervisor_home::SupervisorId>) {
    let read = match home {
        None => Ok(ferryx_hub::supervisor_home::MachineSupervisors::default()),
        Some(home) => ferryx_hub::supervisor_home::load_supervisors_in(home),
    };
    match read {
        Ok(settings) => {
            let hosted = match settings.hosted_bot() {
                Some(bot) => HostedBot::Bot(bot),
                None => HostedBot::Unhosted,
            };
            (hosted, settings.hosted_bots)
        }
        Err(error) => {
            tracing::warn!(%error, "the hosted supervisor bot is unknown; no lease is followed");
            (HostedBot::Unreadable(error.code()), Vec::new())
        }
    }
}

/// Reads the hosted bot from `<home>/.ferryx/supervisors.json` (blocking file I/O on a
/// blocking thread). No home directory hosts `default`, as a missing file does.
pub async fn read_hosted_bot() -> HostedBot {
    read_hosted_bot_for_home(ferryx_hub::hub_env::home_dir()).await
}

pub async fn read_hosted_bot_for_home(home: Option<std::path::PathBuf>) -> HostedBot {
    let read = ferryx_foundation::blocking::run_blocking(move || {
        Ok(read_hosted_bots_and_primary_in(home.as_deref()))
    })
    .await;
    let (hosted, bots) = match read {
        Ok(pair) => pair,
        Err(error) => {
            tracing::warn!(%error, "the hosted supervisor bot was not read; no lease is followed");
            (
                HostedBot::Unreadable("SUPERVISORS_FILE_UNREADABLE"),
                Vec::new(),
            )
        }
    };
    // The first read names a process's bot (CLI, MCP). After that only boot and a switch change
    // it, so reading the file while a switch is under way never renames a running hub.
    if with_hosted(|slot| slot.is_none()) {
        set_hosted_bots_state(hosted.clone(), bots);
    }
    hosted
}

/// Reads [`BootLeaseFacts`] from this machine's data directory: the hosted bot first, then
/// that bot's own lease file.
pub async fn boot_lease_facts() -> BootLeaseFacts {
    use crate::daemon::supervisor_lease_client::{lease_file_path_for, load_persisted};
    // Resolved here, as the lease file below: both are read from the same directory.
    let dir = crate::remote::auth::canonical_remote_dir();
    let enrolled = ferryx_foundation::blocking::run_blocking(move || {
        Ok(dir.is_some_and(|dir| {
            crate::account::enroll_client::load_enrollment_record_in(&dir).is_some()
        }))
    })
    .await
    .unwrap_or(false);
    let hosted = read_hosted_bot().await;
    let persisted = match hosted.bot() {
        Some(bot) => load_persisted(lease_file_path_for(bot)).await,
        None => None,
    };
    BootLeaseFacts {
        enrolled,
        persisted,
        hosted,
    }
}

/// The pending lease a boot without a relay client holds, `None` for an account-less install
/// that hosts `default` and never saw a lease-capable relay (it runs unleased with fence 0, as
/// before). A machine hosting another bot always holds one (that bot is never unleased; without
/// an account it stays stopped), and a machine hosting no bot holds one that never runs a
/// generation.
pub fn boot_pending_lease(
    facts: BootLeaseFacts,
    remote: Arc<RemoteGatewayState>,
) -> Option<Arc<PendingLease>> {
    let BootLeaseFacts {
        enrolled,
        persisted,
        hosted,
    } = facts;
    let relay_mode_off = Box::new(move || {
        remote.config.read().mode != crate::remote::state::RemoteNetworkMode::Relay
    });
    let bot = match hosted.bot() {
        Some(bot) => bot,
        None => {
            return Some(Arc::new(PendingLease::blocked(
                hosted.not_leased(),
                relay_mode_off,
            )))
        }
    };
    if !bot.is_default() {
        if !enrolled {
            return Some(Arc::new(PendingLease::blocked(
                Some((
                    crate::daemon::supervisor_lease_role::SUPERVISOR_ACCOUNT_REQUIRED,
                    ACCOUNT_REQUIRED_MESSAGE,
                )),
                relay_mode_off,
            )));
        }
    } else if !crate::daemon::supervisor_lease_role::boot_requires_lease(
        enrolled,
        persisted.as_ref(),
    ) {
        return None;
    }
    Some(Arc::new(PendingLease::new(
        &persisted.unwrap_or_default(),
        relay_mode_off,
    )))
}

/// The gate a relay binds to when this machine leases no bot: the same never-running pending
/// lease, so a published relay never starts a lease client for a bot this machine does not
/// host. The task ends at once.
pub fn unleased_bot_gate(hosted: &HostedBot) -> (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>) {
    let gate: Arc<dyn LeaseGate> = Arc::new(PendingLease::blocked(
        hosted.not_leased(),
        Box::new(|| false),
    ));
    install_holder_gate(Some(Arc::clone(&gate)));
    (gate, ferryx_foundation::task::spawn(async {}))
}

/// Waits [`BOOT_UNREACHABLE_AFTER`] for a relay client; without one the pending lease applies
/// the provisional rule and, when it allows, starts the hub through `wanted`. `follow_relay`
/// aborts this wait when it binds a relay.
///
/// [`BOOT_UNREACHABLE_AFTER`]: crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER
pub async fn provisional_after_boot_wait(
    pending: Arc<PendingLease>,
    wanted: tokio::sync::watch::Sender<bool>,
) {
    tokio::time::sleep(crate::daemon::supervisor_lease_client::BOOT_UNREACHABLE_AFTER).await;
    if pending.relay_unreachable() {
        tracing::info!(
            "no relay client at boot: hub runs provisionally (last holder, single machine)"
        );
        wanted.send_replace(true);
    } else {
        tracing::info!(
            "no relay client at boot: hub stays on standby until the relay arbitrates the lease"
        );
    }
    // The lease is now reported unavailable: the owner hears it once instead of a silent
    // standby. `follow_relay` aborts this task before it gets here once a relay is bound.
    if let Some(launch) = supervisor_launch() {
        launch.effects.self_check(&launch).await;
    }
}

#[async_trait]
impl LeaseGate for crate::daemon::supervisor_lease_client::SupervisorLeaseHandle {
    fn allows_hub(&self) -> bool {
        self.state().may_act_now()
    }

    fn current_role(&self) -> crate::daemon::supervisor_lease_role::Role {
        self.state().role()
    }

    async fn try_acquire(&self) -> Option<crate::daemon::supervisor_lease_role::Role> {
        self.acquire(false).await
    }

    fn takeover_wait(&self) -> std::time::Duration {
        self.state().takeover_wait()
    }

    fn lease_expires_in(&self) -> u64 {
        self.state().lease_expires_in()
    }

    fn no_holder_for(&self) -> Option<std::time::Duration> {
        self.state().no_holder_for()
    }

    /// The client's own alert, so status and the self-check line it drives always agree.
    fn no_holder_alert(&self) -> bool {
        self.state().no_holder_alert()
    }

    /// Its relay control session is down: nothing tells who holds the lease.
    fn unavailable(&self) -> Option<(&'static str, &'static str)> {
        self.state().unavailable()
    }

    fn view_settled(&self) -> bool {
        self.state().view_settled()
    }

    fn no_holder_span(&self) -> Option<(u64, u64)> {
        self.state().no_holder_span()
    }

    fn lease_peers(&self) -> Option<crate::daemon::supervisor_lease_client::LeasePeers> {
        self.state().lease_peers()
    }

    fn live_grant(&self) -> Option<crate::daemon::supervisor_lease_client::LiveGrant> {
        self.state().live_grant()
    }
}

pub fn lease_gate() -> Option<Arc<dyn LeaseGate>> {
    slot_get(&LEASE_GATE)
}

pub fn set_lease_gate(gate: Option<Arc<dyn LeaseGate>>) {
    slot_set(&LEASE_GATE, gate);
}

/// The checkpoint fields of the lease status: (checkpoint id, its age in seconds, why a
/// standby would not take over), from the checkpoint state's promotion `status`.
pub fn checkpoint_status_fields(
    status: crate::supervisor_checkpoint::PromotionStatus,
) -> (
    Option<String>,
    Option<u64>,
    Option<ferryx_hub::control::PromotionBlock>,
) {
    let block = status
        .block_code
        .map(|code| ferryx_hub::control::PromotionBlock {
            code,
            message: status.block_reason.unwrap_or_default(),
        });
    (status.checkpoint_id, status.checkpoint_age_secs, block)
}

/// The status `adoptable` field from this machine's adoptable archived goals
/// ([`adoptable_goals`]): absent when there are none.
pub fn status_adoptable(
    goals: Vec<ferryx_hub::adoption::AdoptableGoal>,
) -> Option<Vec<ferryx_hub::control::AdoptableGoal>> {
    if goals.is_empty() {
        return None;
    }
    Some(
        goals
            .into_iter()
            .map(|goal| ferryx_hub::control::AdoptableGoal {
                goal_id: goal.goal_id,
                title: goal.title,
                supervisor_id: goal.supervisor_id,
                from_machine: goal.from_machine,
            })
            .collect(),
    )
}

/// The supervisor lease as `status` and the snapshot report it. `pool` is the open hub
/// database (for checkpoint hosts it could not map); `None` before the hub opened.
pub async fn live_lease(
    pool: Option<&ferryx_hub::goals::SqlitePool>,
) -> ferryx_hub::control::LiveLease {
    let unmapped_hosts = match pool {
        Some(pool) => ferryx_hub::control::unmapped_hosts(pool).await,
        None => Vec::new(),
    };
    let mut lease = lease_status(lease_gate().as_deref());
    lease.unmapped_hosts = unmapped_hosts;
    lease.adoptable = status_adoptable(adoptable_goals().await);
    let peers = lease_gate().and_then(|gate| gate.lease_peers());
    if peers.is_some() {
        let hosts = crate::supervisor_move::paired_host_views().await;
        lease.machines_without_lease = machines_without_lease(peers.as_ref(), &hosts);
    }
    // Only the holder's own term pushes fences; a standby's last gate is a past term.
    if lease.role == ferryx_hub::control::LeaseRole::Holder {
        lease.unreachable_hosts = slot_get(&FENCE_GATE)
            .map(|gate| gate.unreachable_hosts())
            .unwrap_or_default()
            .into_iter()
            .map(|(host, reason)| ferryx_hub::control::UnreachableHost { host, reason })
            .collect();
    }
    if let Some(pool) = pool {
        lease.jobs_stopped = stop_out_of_reach(pool, &lease).await;
    }
    lease
}

/// Why this standby's scheduled jobs stay stopped whatever the owner says to the holder: the stop
/// was said here, and the holder's release ([`OLDER_HOLDER`]) neither takes it nor passes a
/// "resume" on.
async fn stop_out_of_reach(
    pool: &ferryx_hub::goals::SqlitePool,
    lease: &ferryx_hub::control::LiveLease,
) -> Option<String> {
    let older = slot_get(&OLDER_HOLDER)?;
    if lease.role != ferryx_hub::control::LeaseRole::Standby
        || lease.holder_machine_id != older.machine_id
    {
        return None;
    }
    match ferryx_hub::cron_pin::held_by_stop(pool, &ferryx_hub::cron_pin::current()).await {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => {
            tracing::warn!(%error, "the owner's stop was not read for the lease status");
            return None;
        }
    }
    let holder = lease.known_holder()?;
    Some(format!(
        "you said \"stop everything\" while it ran the supervisor, and the Ferryx on {holder} is \
         too old to pass a \"resume\" on to it. Update Ferryx on {holder}, then say \"resume\"."
    ))
}

/// Account machines the relay has not seen speak `supervisorLeaseV1` (they run a daemon that
/// predates the lease and would run a supervisor of their own). Only when the relay counts
/// more account machines than ones that speak it, whichever bot they run: the paired machine hosts
/// it did not list are named by label, and any shortfall the paired hosts cannot name is counted.
/// An unlisted paired host that is offline runs nothing now and is left out of both. Empty without
/// a relay answer carrying that list: an older relay's per-bot list says nothing about a machine
/// that runs another bot, so it is not compared.
pub fn machines_without_lease(
    peers: Option<&crate::daemon::supervisor_lease_client::LeasePeers>,
    hosts: &[crate::paired_host::inventory::HostView],
) -> Vec<String> {
    use crate::paired_host::inventory::GrantScope;
    let Some((peers, speaking)) = peers.and_then(|peers| Some((peers, peers.speaking.as_ref()?)))
    else {
        return Vec::new();
    };
    let total = peers
        .account_machine_count
        .map_or(0, |count| count as usize);
    let mut seen = std::collections::BTreeSet::new();
    let (online, offline): (Vec<_>, Vec<_>) = hosts
        .iter()
        .filter(|host| host.grant_scope == GrantScope::Machine)
        .filter(|host| !speaking.contains(&host.machine_id))
        .filter(|host| seen.insert(host.machine_id.clone()))
        .partition(|host| host.online);
    let missing = total.saturating_sub(speaking.len() + offline.len());
    if missing == 0 {
        return Vec::new();
    }
    let mut names: Vec<String> = online
        .into_iter()
        .map(|host| {
            if host.display_label.is_empty() {
                host.machine_id.clone()
            } else {
                host.display_label.clone()
            }
        })
        .collect();
    let unnamed = missing.saturating_sub(names.len());
    if unnamed > 0 {
        names.push(format!(
            "{unnamed} unpaired machine{}",
            if unnamed == 1 { "" } else { "s" }
        ));
    }
    names
}

/// The lease fields `gate` answers (role, holder, fence, expiry), plus the pairing, drop
/// counter and checkpoint fields. No lease client: a holder with fence 0 (unleased hub).
pub fn lease_status(gate: Option<&dyn LeaseGate>) -> ferryx_hub::control::LiveLease {
    lease_status_with(
        gate,
        crate::supervisor_checkpoint::promotion_status(unix_now()),
    )
}

/// [`lease_status`] with the checkpoint fields taken from `checkpoints`.
pub fn lease_status_with(
    gate: Option<&dyn LeaseGate>,
    checkpoints: crate::supervisor_checkpoint::PromotionStatus,
) -> ferryx_hub::control::LiveLease {
    use crate::daemon::supervisor_lease_role::Role;
    use ferryx_hub::control::{LeaseRole, LiveLease};
    let takeover_problem =
        checkpoints
            .takeover_problem
            .clone()
            .map(|trouble| ferryx_hub::control::PromotionBlock {
                code: trouble.code,
                message: trouble.message,
            });
    let (checkpoint_id, checkpoint_age, promotion_block_reason) =
        checkpoint_status_fields(checkpoints);
    let mut lease = LiveLease {
        role: LeaseRole::Holder,
        holder_paired: holder_paired(),
        checkpoint_id,
        checkpoint_age,
        promotion_block_reason,
        observe_dropped: observe_dropped(),
        chat_problems: ferryx_hub::chat_gate::gate()
            .current(ferryx_hub::config::configured_secret)
            .into_iter()
            .map(|reason| ferryx_hub::control::PromotionBlock {
                code: reason.code.to_owned(),
                message: reason.message,
            })
            .collect(),
        ..LiveLease::default()
    };
    let Some(gate) = gate else {
        return lease;
    };
    lease.lease_unavailable =
        gate.unavailable()
            .map(|(code, message)| ferryx_hub::control::PromotionBlock {
                code: code.to_owned(),
                message: message.to_owned(),
            });
    match gate.current_role() {
        Role::Holder { fence } => {
            lease.fence = fence;
            lease.lease_expires_in = gate.lease_expires_in();
            lease.takeover_problem = takeover_problem;
        }
        Role::Provisional => {}
        Role::Standby {
            holder_machine_id,
            holder_label,
            fence,
        } => {
            lease.role = LeaseRole::Standby;
            lease.holder_machine_id = holder_machine_id;
            lease.holder_label = holder_label;
            lease.fence = fence.unwrap_or(0);
            lease.no_holder_past_ttl = gate.no_holder_alert();
        }
        Role::Unleased { .. } => lease.role = LeaseRole::Unleased,
    }
    lease
}

/// Installs (or clears) the stop signal [`stand_down_now`] sends on.
pub fn install_lease_stop(stop: Option<Arc<tokio::sync::watch::Sender<bool>>>) {
    slot_set(&LEASE_STOP, stop);
}

/// Stands the hub down through the lease's own path: the same `false` the lease client's
/// stop sends, so [`follow_lease`] aborts the generation. A no-op without a lease client.
pub fn stand_down_now() {
    if let Some(stop) = slot_get(&LEASE_STOP) {
        tracing::info!("supervisor fence refused; standing the hub down");
        stop.send_replace(false);
    }
}

/// Installs the lease as the hub crate's holder predicate (chat sends, goal settles), or
/// removes it for an unleased hub.
pub fn install_holder_gate(lease: Option<Arc<dyn LeaseGate>>) {
    // Tests: the predicate answers only on the installing thread (as `hub_slot!` scopes the
    // other hub slots), so a standby installed by one test never gates another's sends.
    #[cfg(any(test, feature = "test-support"))]
    let lease = lease.map(|lease| -> Arc<dyn LeaseGate> {
        Arc::new(ThreadScopedLease {
            lease,
            thread: std::thread::current().id(),
        })
    });
    let gate = lease
        .map(|lease| -> ferryx_hub::holder::HolderGate { Arc::new(move || lease.may_act_now()) });
    ferryx_hub::holder::install(gate);
}

#[cfg(any(test, feature = "test-support"))]
#[async_trait]
impl LeaseGate for ThreadScopedLease {
    fn allows_hub(&self) -> bool {
        std::thread::current().id() != self.thread || self.lease.allows_hub()
    }

    fn current_role(&self) -> crate::daemon::supervisor_lease_role::Role {
        self.lease.current_role()
    }

    async fn try_acquire(&self) -> Option<crate::daemon::supervisor_lease_role::Role> {
        self.lease.try_acquire().await
    }

    fn may_act_now(&self) -> bool {
        std::thread::current().id() != self.thread || self.lease.may_act_now()
    }
}

/// The holder a standby names in a refusal; `None` when this daemon may serve (holder,
/// provisional, or no lease client at all).
pub fn standby_holder() -> Option<(Option<String>, Option<String>)> {
    let lease = lease_gate();
    // The gate may already be the next bot's; a request that lost its bot names no holder.
    if !admitted_is_hosted() {
        return None;
    }
    let lease = lease?;
    if lease.may_act_now() {
        return None;
    }
    match standby_error(&lease.current_role()) {
        HubStartError::Standby {
            holder_machine_id,
            holder_label,
        } => Some((holder_machine_id, holder_label)),
        _ => Some((None, None)),
    }
}

/// Why a daemon with no lease gate installed (a parked hub) must not let a local reader serve
/// supervisor state, with the codes boot uses: only `default` may be served unleased. `None`
/// while a gate is installed (its role answers) or the hosted bot is `default`.
pub async fn ungated_role_refusal(
    home: Option<std::path::PathBuf>,
    remote_dir: Option<std::path::PathBuf>,
) -> Option<(&'static str, &'static str)> {
    if lease_gate().is_some() {
        return None;
    }
    let read = ferryx_foundation::blocking::run_blocking(move || {
        let hosted = read_hosted_bot_in(home.as_deref());
        let Some(bot) = hosted.bot() else {
            return Ok(hosted.not_leased());
        };
        if bot.is_default() {
            return Ok(None);
        }
        let enrolled = remote_dir
            .as_deref()
            .and_then(crate::account::enroll_client::load_enrollment_record_in)
            .is_some();
        Ok(Some(if enrolled {
            (
                "SUPERVISOR_UNAVAILABLE",
                "this daemon follows no lease for its hosted supervisor bot (the supervisor hub is not running)",
            )
        } else {
            (
                crate::daemon::supervisor_lease_role::SUPERVISOR_ACCOUNT_REQUIRED,
                ACCOUNT_REQUIRED_MESSAGE,
            )
        }))
    })
    .await;
    read.unwrap_or_else(|error| {
        tracing::warn!(%error, "the hosted supervisor bot was not read; refusing its state");
        Some((
            "SUPERVISOR_UNAVAILABLE",
            "the hosted supervisor bot could not be read",
        ))
    })
}

/// SUPERVISOR_STANDBY (409) naming the holder, when this daemon is on standby.
pub fn standby_refusal() -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    standby_holder()
        .map(|(id, label)| ferryx_hub::holder::standby_failure(id.as_deref(), label.as_deref()))
}

/// The control.sock answer to an op only the lease holder may run, when this daemon is on
/// standby: `{"status":"standby","op":..,"code":"SUPERVISOR_STANDBY","holder":..}`. Report
/// intake and cron rerun approval are holder-only; reads (status, report_status) and
/// start/stop are not refused here.
#[cfg(any(unix, test, feature = "test-support"))]
pub fn standby_control_refusal(op: &ferryx_hub::control::ControlOp) -> Option<Value> {
    use ferryx_hub::control::ControlOp;
    let name = match op {
        ControlOp::Report(_) => "report",
        ControlOp::ReportMutate(_) => "report_mutate",
        ControlOp::ReportAdopt(_) => "report_adopt",
        ControlOp::ApproveRerun(_) => "approve_rerun",
        _ => return None,
    };
    let refusal = standby_refusal()?;
    let holder = refusal.holder.clone().and_then(|(id, label)| label.or(id));
    Some(json!({
        "status": "standby",
        "op": name,
        "code": refusal.code,
        "error": refusal.message,
        "holder": holder,
    }))
}

/// The control.sock answer to `report`, `report_mutate` or `report_adopt`; a standby refuses
/// them before anything is stored. `None` for any other op.
#[cfg(any(unix, test, feature = "test-support"))]
pub async fn report_control_reply(
    launch: &HubLaunch,
    op: &ferryx_hub::control::ControlOp,
) -> Option<Value> {
    use ferryx_hub::control::ControlOp;
    if let Some(refusal) = standby_control_refusal(op) {
        return Some(refusal);
    }
    let pool = &launch.hub.pool;
    Some(match op {
        ControlOp::Report(request) => {
            ferryx_hub::control::report_reply(
                pool,
                &launch.hub.owner_session().storage_key(),
                request,
            )
            .await
        }
        ControlOp::ReportMutate(request) => ferryx_hub::report_mutation::reply(pool, request).await,
        ControlOp::ReportAdopt(request) => ferryx_hub::report_adoption::reply(pool, request).await,
        _ => return None,
    })
}

/// Puts this thread's daemon on standby behind `holder` (machine id, label), or with `None`
/// back to no lease client (route tests).
#[cfg(any(test, feature = "test-support"))]
pub fn stand_by_for_test(holder: Option<(&str, &str)>) {
    use crate::daemon::supervisor_lease_role::Role;
    struct Standby(String, String);
    #[async_trait]
    impl LeaseGate for Standby {
        fn allows_hub(&self) -> bool {
            false
        }
        fn current_role(&self) -> Role {
            Role::Standby {
                holder_machine_id: Some(self.0.clone()),
                holder_label: Some(self.1.clone()),
                fence: Some(1),
            }
        }
        async fn try_acquire(&self) -> Option<Role> {
            Some(self.current_role())
        }
    }
    set_lease_gate(holder.map(|(id, label)| {
        Arc::new(Standby(id.to_owned(), label.to_owned())) as Arc<dyn LeaseGate>
    }));
}

/// Hook observations a standby could not apply (they belong to the holder's hub).
pub static OBSERVE_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many local pane observations this standby dropped instead of writing its own hub DB.
pub fn observe_dropped() -> u64 {
    OBSERVE_DROPPED.load(std::sync::atomic::Ordering::Relaxed)
}

/// True when this daemon is on standby: the observation goes to the paired holder (which
/// supervises this machine's panes) instead of a hub database nobody reads; an unknown or
/// unpaired holder drops it with a warning and the `observe_dropped` counter.
pub fn drop_observation_on_standby(what: &str, observation: impl FnOnce() -> Value) -> bool {
    let Some((holder_machine_id, holder_label)) = standby_holder() else {
        return false;
    };
    let holder = holder_link::Holder {
        machine_id: holder_machine_id,
        label: holder_label,
    };
    if holder.machine_id.is_none() && holder.label.is_none() {
        if holder_paired() {
            note_dropped(what, &holder);
        }
        return true;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        if holder_paired() {
            note_dropped(what, &holder);
        }
        return true;
    };
    let observation = observation();
    let what = what.to_owned();
    runtime.spawn(ferryx_foundation::task::boxed(async move {
        let hosts = holder_link::DaemonPairedHosts(DaemonClient::new());
        let sent = holder_link::LINK
            .forward(
                &holder,
                &hosts,
                &holder_link::AccountService,
                holder_observe(observation),
            )
            .await;
        match sent {
            Ok(_) => OBSERVE_DROPPED.store(0, std::sync::atomic::Ordering::Relaxed),
            Err(failure) => {
                tracing::debug!(code = %failure.code, "observation not forwarded");
                if holder_paired() {
                    note_dropped(&what, &holder);
                }
            }
        }
    }));
    true
}

/// An observation this standby could not hand to the holder: counted and logged.
pub fn note_dropped(what: &str, holder: &holder_link::Holder) {
    OBSERVE_DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tracing::warn!(what, holder = ?holder.label.as_ref().or(holder.machine_id.as_ref()), "standby dropped a supervisor observation");
}

pub fn holder_observe(mut observation: Value) -> crate::paired_host::client::Operation {
    if let Some(object) = observation.as_object_mut() {
        object
            .entry("supervisorId".to_owned())
            .or_insert_with(|| Value::String(hosted_bot_or_default().as_str().to_owned()));
    }
    crate::paired_host::client::Operation::SupervisorObserve { observation }
}

/// Whether this machine holds a usable agent-control grant on the supervisor holder (the
/// snapshot's `hub.holderPaired`, read by status).
pub fn holder_paired() -> bool {
    holder_link::LINK.holder_paired()
}

/// `"paired"`, `"not paired to holder"` or `"no holder"`.
pub fn holder_pairing_state() -> &'static str {
    holder_link::LINK.pairing_state()
}

/// Why this machine is not paired to the holder when the owner can fix it: no account session.
pub fn holder_pairing_reason() -> Option<&'static str> {
    holder_link::LINK.pairing_reason()
}

/// The holder, when this daemon is on standby.
pub fn current_holder() -> Option<holder_link::Holder> {
    standby_holder().map(|(machine_id, label)| holder_link::Holder { machine_id, label })
}

/// The machine behind the device an observation came from.
#[derive(Debug, Clone, Copy, Default)]
pub struct Observer<'a> {
    /// The machine the account vouched for.
    pub account_machine: Option<&'a str>,
    /// The device's own installation id, which names the machine without the account.
    pub installation: Option<&'a str>,
}

/// The holder applies a standby's observation of its own panes as if local, with `host_id`
/// the sender machine's paired host key on this holder (the key its remote panes are bound
/// under): a keystroke burst, a relayed input, or a worker report. A machine this holder has not
/// paired supervises nothing here, but its lines for the owner and the owner's stop or resume said
/// to it are taken when the account vouches for it: a standby pairs itself to the holder, not the
/// holder to it.
pub async fn apply_observation(
    sender: Observer<'_>,
    hosts: &[crate::paired_host::inventory::HostView],
    observation: Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::RequestFailure;
    if let Some(refusal) = standby_refusal() {
        return Err(refusal);
    }
    ensure_open().await;
    let Some((hub, _)) = supervisor_view() else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor hub is not open in this daemon",
        ));
    };
    let Some(machine_id) = sender.account_machine.or(sender.installation) else {
        return Err(RequestFailure::new(
            "FORBIDDEN",
            "the observing device names no machine",
        ));
    };
    let host_id = observer_host(hosts, machine_id);
    if sender.account_machine.is_some() || host_id.is_some() {
        match observation["kind"].as_str() {
            Some("ownerNotice") => {
                return take_owner_notice(&hub, &observation).await;
            }
            Some(super::holder_events::OWNER_DECISION) => {
                return take_owner_decision(&hub.pool, &observation).await;
            }
            _ => {}
        }
    }
    let Some(host_id) = host_id else {
        return Err(RequestFailure::new(
            "NOT_FOUND",
            format!("machine {machine_id} is not a paired host of the supervisor holder"),
        ));
    };
    apply_observation_to(&hub.pool, &host_id, observation).await
}

/// How long the answer to a standby waits for the outcome of posting its line; the standby asks
/// again later.
const NOTICE_DELIVERY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Keeps a line a standby has for the owner and posts it from this holder's own outbox, once. The
/// answer says whether it is delivered.
async fn take_owner_notice(
    hub: &ferryx_hub::Hub,
    observation: &Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::RequestFailure;
    let field = |name: &str| observation[name].as_str();
    let (Some(key), Some(line)) = (field("key"), field("text")) else {
        return Err(RequestFailure::new(
            "INVALID_REQUEST",
            "observation: an owner notice needs key and text",
        ));
    };
    let owner = hub.owner_session().storage_key();
    let storage = |error: HubError| RequestFailure::new("STORAGE", error.to_string());
    let mut delivered = ferryx_hub::spend_guard::take_notice(&hub.pool, key, line)
        .await
        .map_err(storage)?;
    if !delivered {
        let within = NOTICE_DELIVERY_WAIT;
        delivered = ferryx_hub::spend_guard::deliver_notice(&hub.pool, &owner, key, within)
            .await
            .map_err(storage)?;
    }
    Ok(json!({ "ok": true, "delivered": delivered }))
}

/// Takes the stop or resume a standby has for this holder.
async fn take_owner_decision(
    pool: &ferryx_hub::goals::SqlitePool,
    observation: &Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::RequestFailure;
    use serde::Deserialize;
    let said = ferryx_hub::supervisor::owner_decision::OwnerDecision::deserialize(observation)
        .map_err(|error| RequestFailure::new("INVALID_REQUEST", format!("observation: {error}")))?;
    ferryx_hub::supervisor::owner_commands::take_standby_stop(pool, &said)
        .await
        .map_err(|error| RequestFailure::new("STORAGE", error.to_string()))?;
    Ok(json!({ "ok": true }))
}

/// The paired host key this holder binds `machine_id`'s panes under
/// (`<origin>/host/<machine>`), when it paired that machine.
pub fn observer_host(
    hosts: &[crate::paired_host::inventory::HostView],
    machine_id: &str,
) -> Option<String> {
    hosts
        .iter()
        .find(|host| host.machine_id == machine_id)
        .map(|host| host.host_id.clone())
}

pub async fn apply_observation_to(
    pool: &ferryx_hub::goals::SqlitePool,
    host_id: &str,
    observation: Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    use ferryx_hub::supervisor::request::RequestFailure;
    let invalid =
        |what: &str| RequestFailure::new("INVALID_REQUEST", format!("observation: {what}"));
    let text = |key: &str| {
        observation[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| invalid(key))
    };
    let storage = |error: HubError| RequestFailure::new("STORAGE", error.to_string());
    match observation["kind"].as_str() {
        Some("keystrokes") => {
            let now_ms = observation["nowMs"]
                .as_u64()
                .ok_or_else(|| invalid("nowMs"))?;
            let recorded = record_forwarded_keystrokes(
                pool,
                &KEYSTROKE_BURSTS,
                host_id,
                &text("sessionId")?,
                now_ms,
            )
            .await
            .map_err(storage)?;
            Ok(json!({ "ok": true, "recorded": recorded, "hostId": host_id }))
        }
        Some("agentControlInput") => {
            let op: AgentControlOp =
                serde_json::from_value(observation["op"].clone()).map_err(|_| invalid("op"))?;
            let recorded = record_forwarded_control_turn(pool, host_id, &op)
                .await
                .map_err(storage)?;
            Ok(json!({ "ok": true, "recorded": recorded, "hostId": host_id }))
        }
        Some("workerReport") => {
            match ferryx_hub::lanes::dispatch::report_from_worker(
                pool,
                &generation_runtime(),
                host_id,
                &text("sessionId")?,
                &text("eventId")?,
                &text("body")?,
            )
            .await
            {
                Ok(report) => {
                    let mut value = json!(report);
                    value["ok"] = json!(true);
                    Ok(value)
                }
                Err(error) => Err(RequestFailure::new(error.code(), error.to_string())),
            }
        }
        _ => Err(invalid("kind")),
    }
}

pub fn standby_error(role: &crate::daemon::supervisor_lease_role::Role) -> HubStartError {
    use crate::daemon::supervisor_lease_role::Role;
    match role {
        Role::Standby {
            holder_machine_id,
            holder_label,
            ..
        } => HubStartError::Standby {
            holder_machine_id: holder_machine_id.clone(),
            holder_label: holder_label.clone(),
        },
        _ => HubStartError::Standby {
            holder_machine_id: None,
            holder_label: None,
        },
    }
}

/// The control.sock answer to a start refused on standby: `{"status":"standby","holder":...}`.
/// `holder` is the holder's label (its machine id when it has none, null when unknown).
#[cfg(any(unix, test, feature = "test-support"))]
pub fn standby_reply(error: &HubStartError) -> Value {
    let holder = match error {
        HubStartError::Standby {
            holder_machine_id,
            holder_label,
        } => holder_label.clone().or_else(|| holder_machine_id.clone()),
        _ => None,
    };
    json!({ "status": "standby", "op": "start", "holder": holder })
}

impl crate::daemon::supervisor_lease_client::HubSwitch for HubLeaseSwitch {
    fn start_hub(&self) {
        self.wanted.send_replace(true);
    }

    fn stop_hub(&self, reason: crate::daemon::supervisor_lease_role::StandDownReason) {
        tracing::info!(?reason, "supervisor lease stand-down");
        self.wanted.send_replace(false);
    }
}

/// Starts the lease client over `relay`'s control channel.
/// The client leases `supervisor`, the one bot this machine hosts: its frames name that bot,
/// its role latch and standby state are that bot's, and its fence stamps that bot's inputs.
pub async fn spawn_lease_client(
    relay: crate::remote::relay_client::RelayClient,
    wanted: tokio::sync::watch::Sender<bool>,
    host: Arc<dyn HubDaemonHost>,
    carried: Option<crate::daemon::supervisor_lease_client::LiveGrant>,
    supervisor: ferryx_hub::supervisor_home::SupervisorId,
) -> (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>) {
    let enrollment = ferryx_foundation::blocking::run_blocking(|| {
        Ok(crate::account::enroll_client::load_enrollment_record())
    })
    .await
    .ok()
    .flatten();
    let account = enrollment.map(|record| record.account_id);
    let machine_id = lease_machine_id().await;
    // A handover successor renews the lease its predecessor handed over at commit (same
    // machine id and fence) instead of acquiring a new one; a rebind finds it already taken.
    let config = crate::daemon::supervisor_lease_client::LeaseClientConfig {
        // A rebind to a replaced relay resumes the grant the replaced client still held.
        resumed: carried,
        ..lease_client_config(machine_id, account, supervisor, host.as_ref())
    };
    bind_lease_client(config, Arc::new(relay), wanted, host).await
}

/// Runs the lease client `config` describes over `relay` and installs everything that follows
/// it: the hub switch, the handover source, the input fence, the move handle and the holder gate.
pub async fn bind_lease_client<T>(
    config: crate::daemon::supervisor_lease_client::LeaseClientConfig,
    relay: Arc<T>,
    wanted: tokio::sync::watch::Sender<bool>,
    host: impl IntoHubDaemonHost,
) -> (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)
where
    T: crate::daemon::supervisor_lease_client::LeaseTransport + ?Sized,
{
    use crate::daemon::supervisor_lease_client::spawn_supervisor_lease_client;
    let host = host.into_hub_daemon_host();
    let own_machine_id = config.machine_id.clone();
    // One Arc for the switch and the stop signal: `stand_down_now` sends on the watch the
    // switch drives (clones of a watch sender share its channel, so `follow_relay`'s too).
    let wanted = Arc::new(wanted);
    install_lease_stop(Some(Arc::clone(&wanted)));
    let (handle, task) =
        spawn_supervisor_lease_client(config, relay, Arc::new(HubLeaseSwitch { wanted })).await;
    LEASE_CLIENT.track(&task);
    // A later handover commit freezes this client and hands its lease to the successor.
    let handover: Arc<dyn crate::daemon::handover::SupervisorLeaseHandover> =
        Arc::new(handle.state().clone());
    host.set_supervisor_lease(Some(handover));
    // Supervisor inputs are stamped with this lease's fence, checked right before each send;
    // a rebound client replaces the previous client's source.
    let source: Arc<dyn crate::agent_control::fence::SupervisorFenceSource> =
        Arc::new(handle.state().clone());
    crate::agent_control::fence::install_source(Some(source));
    // A move drives this client; a rebound client replaces the previous client's handle.
    slot_set(&LEASE_HANDLE, Some(handle.clone()));
    LEASE_INSTALLED.notify_waiters();
    let roles = handle.subscribe();
    let handle_roles = handle.subscribe();
    let gate_roles = handle.subscribe();
    let no_holder = handle.state().subscribe_no_holder_alert();
    let client_alive = handle.state().subscribe_no_holder_alert();
    let settled = handle.state().subscribe_view_settled();
    let delivered_state = handle.state().clone();
    let gate: Arc<dyn LeaseGate> = Arc::new(handle);
    // The hub crate's holder predicate (chat sends, goal settles) follows this client; a
    // rebound client replaces the previous client's gate.
    install_holder_gate(Some(Arc::clone(&gate)));
    let pairing =
        ferryx_foundation::task::spawn(follow_holder_pairing(handle_roles, own_machine_id.clone()));
    BOOT_TASKS.track(&pairing);
    let archiving = ferryx_foundation::task::spawn(archive_on_first_standby(roles, own_machine_id));
    BOOT_TASKS.track(&archiving);
    let checks =
        ferryx_foundation::task::spawn(self_check_on_lease_change(gate_roles, no_holder, settled));
    BOOT_TASKS.track(&checks);
    let retries = ferryx_foundation::task::spawn(retry_unsent_lines(
        UNSENT_LINES.subscribe(),
        client_alive,
        move |span| delivered_state.note_no_holder_delivered(span),
        retry_self_check_line,
    ));
    BOOT_TASKS.track(&retries);
    (gate, task)
}

/// Runs the hub's start self-check again whenever the lease this machine sees changes (holder,
/// standby under a named holder, unavailable, the account without a holder past
/// [`NO_HOLDER_ALERT_AFTER`]), so the owner hears about a standby once, hears when no machine
/// took the lease, and a promotion retracts a standby line nobody posted yet. A change before
/// the hub is published ([`HUB_PUBLISHED`]) is kept and checked as soon as it is.
///
/// [`NO_HOLDER_ALERT_AFTER`]: crate::daemon::supervisor_lease_client::NO_HOLDER_ALERT_AFTER
async fn self_check_on_lease_change(
    mut roles: tokio::sync::watch::Receiver<crate::daemon::supervisor_lease_role::Role>,
    mut no_holder: tokio::sync::watch::Receiver<bool>,
    mut settled: tokio::sync::watch::Receiver<bool>,
) {
    // One change signal from the watches; it closes (ending the rerun) with any of them.
    let (changed_tx, changed) = tokio::sync::watch::channel(());
    let forward = async move {
        loop {
            let open = tokio::select! {
                changed = roles.changed() => changed.is_ok(),
                changed = no_holder.changed() => changed.is_ok(),
                changed = settled.changed() => changed.is_ok(),
            };
            if !open {
                return;
            }
            changed_tx.send_replace(());
        }
    };
    let rerun = ferryx_hub::lifecycle::rerun_on_change(
        changed,
        HUB_PUBLISHED.subscribe(),
        || {
            let lease = lease_status(lease_gate().as_deref());
            (
                lease.role,
                lease.known_holder(),
                lease.lease_unavailable.is_some(),
                lease.no_holder_past_ttl,
                lease_gate().and_then(|gate| gate.no_holder_span()),
                lease_gate().is_none_or(|gate| gate.view_settled()),
            )
        },
        || async {
            if let Some(launch) = supervisor_launch() {
                launch.effects.self_check(&launch).await;
            }
        },
    );
    tokio::join!(forward, rerun);
}

/// First wait between attempts to post an unsent self-check line; doubled after each attempt up
/// to [`UNSENT_RETRY_MAX`].
const UNSENT_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(30);
/// Longest wait between attempts to post an unsent self-check line.
const UNSENT_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// A no-holder line: its outbox id and the span it is about (the relay's anchor,
/// [`ferryx_hub::readiness::BootFacts::no_holder_span`]).
type NoHolderLine = (i64, Option<(u64, u64)>);

/// The self-check lines [`retry_unsent_lines`] delivers, by outbox id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnsentLines {
    pub ids: Vec<i64>,
    /// The one of `ids` that says no machine holds the lease. It stays listed once delivered,
    /// so a rebound lease client hears of it too.
    no_holder: Option<NoHolderLine>,
}

/// What the newest self-check left to deliver ([`note_self_check_lines`]).
pub static UNSENT_LINES: std::sync::LazyLock<tokio::sync::watch::Sender<UnsentLines>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(UnsentLines::default()).0);

/// Whether a self-check with `facts` ran on the machine that runs the hub.
pub fn runs_hub(facts: &ferryx_hub::readiness::BootFacts) -> bool {
    let holder = ferryx_hub::control::LeaseRole::Holder;
    facts
        .lease
        .as_ref()
        .is_none_or(|lease| lease.role == holder)
}

/// Hands `lines`, recorded by a self-check with `facts`, to [`retry_unsent_lines`]. A holder
/// posts its own lines, so there only a line still left from its standby time stays listed.
pub fn note_self_check_lines(
    facts: &ferryx_hub::readiness::BootFacts,
    lines: &ferryx_hub::readiness::SelfCheckLines,
) {
    note_self_check_lines_on(&UNSENT_LINES, facts, lines);
}

fn note_self_check_lines_on(
    unsent: &tokio::sync::watch::Sender<UnsentLines>,
    facts: &ferryx_hub::readiness::BootFacts,
    lines: &ferryx_hub::readiness::SelfCheckLines,
) {
    let no_holder = facts.lease.as_ref().is_some_and(|lease| {
        lease.role == ferryx_hub::control::LeaseRole::Standby && lease.no_holder_past_ttl
    });
    unsent.send_if_modified(|current| {
        let mut ids = lines.unsent.clone();
        if runs_hub(facts) {
            ids.retain(|id| current.ids.contains(id));
        }
        let told = match lines.line {
            Some(id) => Some((id, facts.no_holder_span)),
            // Told already, about a span the relay did not anchor.
            None => current.no_holder,
        };
        let told = told.filter(|_| no_holder);
        if let Some((id, _)) = told.filter(|(id, _)| !ids.contains(id)) {
            ids.insert(0, id);
        }
        let next = UnsentLines {
            ids,
            no_holder: told,
        };
        let changed = *current != next;
        *current = next;
        changed
    });
}

/// Delivers the self-check lines `lines` names: tries each at once (`attempt`), and those that
/// did not go out again after [`UNSENT_RETRY_FIRST`], then after twice as long each time up to
/// [`UNSENT_RETRY_MAX`]. A standby never runs the holder's flush of queued replies, so nothing
/// else would post them. A line leaves once it was delivered or is no longer to be posted (a
/// newer outcome replaced it); newer lines are tried at once. Only once the no-holder line
/// itself was delivered does `delivered` tell the lease client the span it was about (the
/// client reports it to the relay only while that is the current span, so no other machine
/// raises it). What an attempt returns with its outcome (the loan of the token it used)
/// replaces the one before and is kept until no line is left; `None` keeps the one before.
/// Ends with the lease client (`client` closes).
pub async fn retry_unsent_lines<A, F, K>(
    mut lines: tokio::sync::watch::Receiver<UnsentLines>,
    mut client: tokio::sync::watch::Receiver<bool>,
    delivered: impl Fn(Option<(u64, u64)>),
    attempt: A,
) where
    A: Fn(i64) -> F,
    F: std::future::Future<Output = (ferryx_hub::readiness::LineDelivery, Option<K>)>,
{
    use ferryx_hub::readiness::LineDelivery;
    let closed = async move { while client.changed().await.is_ok() {} };
    let run = async move {
        let mut kept: Option<K> = None;
        loop {
            let UnsentLines { mut ids, no_holder } = lines.borrow_and_update().clone();
            let mut wait = UNSENT_RETRY_FIRST;
            loop {
                let mut left = Vec::new();
                for id in ids {
                    let (outcome, keep) = attempt(id).await;
                    if keep.is_some() {
                        kept = keep;
                    }
                    match outcome {
                        LineDelivery::Delivered => {
                            if let Some((_, span)) = no_holder.filter(|(told, _)| *told == id) {
                                delivered(span);
                            }
                        }
                        LineDelivery::Missing => {}
                        LineDelivery::Pending => left.push(id),
                    }
                }
                ids = left;
                if ids.is_empty() {
                    drop(kept.take());
                }
                tokio::select! {
                    () = tokio::time::sleep(wait), if !ids.is_empty() => {}
                    changed = lines.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        break;
                    }
                }
                wait = wait.saturating_mul(2).min(UNSENT_RETRY_MAX);
            }
        }
    };
    tokio::select! {
        () = closed => {}
        () = run => {}
    }
}

/// [`retry_unsent_lines`] of a hub that waits for a relay: no lease client to tell. Runs until
/// it is aborted.
pub async fn retry_unsent_lines_without_client() {
    let (_open, client) = tokio::sync::watch::channel(true);
    retry_unsent_lines(
        UNSENT_LINES.subscribe(),
        client,
        |_| {},
        retry_self_check_line,
    )
    .await;
}

/// One delivery pass over self-check line `id` (see
/// [`ferryx_hub::readiness::deliver_self_check_line`]), with this machine's delivery keys. A
/// line queued during the hub start waits for the hub to be published. With a lent token the
/// post first waits, bounded, for the relay's answer about it. Returns the loan of that token,
/// `None` when the lease view or the checkpoint could not be read.
pub async fn retry_self_check_line(
    id: i64,
) -> (
    ferryx_hub::readiness::LineDelivery,
    Option<ferryx_hub::chat_gate::Loan<'static>>,
) {
    use ferryx_hub::readiness::LineDelivery;
    let mut published = HUB_PUBLISHED.subscribe();
    if published.wait_for(|open| *open).await.is_err() {
        return (LineDelivery::Pending, None);
    }
    let Some(launch) = supervisor_launch() else {
        return (LineDelivery::Pending, None);
    };
    let Some(settings) = delivery_settings(&launch).await else {
        return (LineDelivery::Pending, None);
    };
    let delivery = SelfCheckDelivery::new(settings);
    let settings = &delivery.settings;
    let ready = async {
        if settings.env.contains_key("SLACK_BOT_TOKEN") {
            let _ = super::chat_tokens::settle(ferryx_hub::chat::slack::PLATFORM).await;
        }
    };
    let pool = &launch.hub.pool;
    let pass = ferryx_hub::readiness::deliver_self_check_line(pool, id, &settings.home, ready);
    let outcome = match settings.run(pass).await {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(%error, "hub self-check line was not retried");
            LineDelivery::Pending
        }
    };
    (outcome, settings.complete.then_some(delivery.lent))
}

/// What the hub's self-check line goes out with: the home session it is queued to and the
/// Slack delivery keys this machine sets nowhere itself, taken from its newest stored
/// checkpoint. A standby that never held the lease got no import, so without them its owner
/// line (the account without a holder above all) has no token or channel to go to.
pub struct DeliverySettings {
    pub home: String,
    pub env: std::collections::BTreeMap<String, String>,
    /// False when the stored checkpoint could not be read, so `env` lacks its keys.
    pub complete: bool,
}

impl DeliverySettings {
    /// Runs `future` with the delivery keys as the hub env's last fallback, in this task only.
    pub async fn run<F: std::future::Future>(&self, future: F) -> F::Output {
        ferryx_hub::hub_env::with_fallback(self.env.clone(), future).await
    }
}

/// [`DeliverySettings`] of a post, with the checkpoint's chat token kept claimed for it.
pub struct SelfCheckDelivery {
    pub settings: DeliverySettings,
    lent: ferryx_hub::chat_gate::Loan<'static>,
}

impl SelfCheckDelivery {
    pub fn new(settings: DeliverySettings) -> Self {
        let secrets = settings
            .env
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()));
        let lent = ferryx_hub::chat_gate::gate().lend(&hosted_bot_or_default(), secrets);
        Self { settings, lent }
    }
}

/// The self-check's delivery settings, `None` while this daemon's lease view is not settled
/// (see [`crate::daemon::supervisor_lease_client::SupervisorLeaseState::view_settled`]): an
/// outcome recorded then could reset the record of a line already told.
pub async fn delivery_settings(launch: &HubLaunch) -> Option<DeliverySettings> {
    if lease_gate().is_some_and(|gate| !gate.view_settled()) {
        return None;
    }
    let mut local_home = launch.hub.home_session();
    if launch.hub.missing_owner_variable().is_some() && local_home.channel_id == local_home.user_id
    {
        // The DM of an owner nobody set: a stand-in name that addresses no one.
        local_home.channel_id.clear();
        local_home.user_id.clear();
    }
    let home_channel_set = !local_home.channel_id.trim().is_empty();
    let on_slack = local_home.platform.eq_ignore_ascii_case("slack");
    let bot = hosted_bot_or_default();
    // The local secret chain reads files: off the async runtime threads.
    let local = ferryx_foundation::blocking::run_blocking(move || {
        // Another bot's token is in its own home, never in the gateway secrets file.
        let token = ferryx_hub::config::configured_secret_for("SLACK_BOT_TOKEN", &bot);
        let gateway_home = ferryx_hub::config::secret_home().filter(|_| bot.is_default());
        Ok(slack_delivery_set_locally(
            |key| ferryx_hub::hub_env::var(key).ok(),
            |path| std::fs::read_to_string(path).ok(),
            gateway_home.as_deref(),
            home_channel_set || token.is_some(),
        ))
    })
    .await
    .unwrap_or(true);
    // Never mixed: a machine with any Slack delivery setting of its own posts with its own.
    let checkpoint = if local || !on_slack {
        Some(std::collections::BTreeMap::new())
    } else {
        checkpoint_delivery_env().await
    };
    let complete = checkpoint.is_some();
    let env = checkpoint.unwrap_or_default();
    let home = home_with_fallback(local_home, &env).storage_key();
    Some(DeliverySettings {
        home,
        env,
        complete,
    })
}

/// Whether this machine sets any Slack delivery setting itself, through the full local chain
/// the hub reads (`lookup` is the daemon environment and the hub env file): the bot token by
/// `SLACK_BOT_TOKEN_FILE`, `SLACK_BOT_TOKEN` or the gateway secrets file under `home`
/// ([`ferryx_hub::config::secret_from_lookup`]), the home channel or owner by their keys or
/// `_FILE` pointers, or one the caller found (`found`: a home channel the hub config resolves,
/// the token of a bot other than `default`).
fn slack_delivery_set_locally(
    lookup: impl Fn(&str) -> Option<String>,
    read: impl Fn(&std::path::Path) -> Option<String>,
    home: Option<&std::path::Path>,
    found: bool,
) -> bool {
    let set = |key: &str| {
        lookup(key).is_some_and(|value| !value.trim().is_empty())
            || lookup(&format!("{key}_FILE")).is_some()
    };
    found
        || ferryx_hub::config::secret_from_lookup("SLACK_BOT_TOKEN", &lookup, &read, home).is_some()
        || set("SLACK_HOME_CHANNEL")
        || set("FERRYX_HUB_SLACK_OWNER")
}

/// `home`, or, when it is a Slack home with no channel (no home channel and no owner set
/// here), the checkpoint's home channel, else its owner's DM.
fn home_with_fallback(
    home: ferryx_hub::chat::session::SessionKey,
    env: &std::collections::BTreeMap<String, String>,
) -> ferryx_hub::chat::session::SessionKey {
    if !home.platform.eq_ignore_ascii_case("slack") || !home.channel_id.trim().is_empty() {
        return home;
    }
    let owner = env
        .get("FERRYX_HUB_SLACK_OWNER")
        .map(|owner| owner.trim().to_owned())
        .filter(|owner| !owner.is_empty());
    let channel = env
        .get("SLACK_HOME_CHANNEL")
        .and_then(|raw| ferryx_hub::config::normalize_slack_home(raw))
        .filter(|channel| !channel.trim().is_empty())
        .or_else(|| owner.clone());
    let Some(channel) = channel else {
        return home;
    };
    let user = if home.user_id.trim().is_empty() {
        owner.unwrap_or_default()
    } else {
        home.user_id.clone()
    };
    ferryx_hub::chat::session::SessionKey::new(
        home.platform.clone(),
        None::<String>,
        channel,
        None::<String>,
        user,
    )
}

/// The Slack delivery keys of the newest checkpoint stored here, read once per checkpoint.
pub static DELIVERY_ENV: std::sync::Mutex<
    Option<(String, std::collections::BTreeMap<String, String>)>,
> = std::sync::Mutex::new(None);

/// [`ferryx_hub::hub_env::archive_delivery_env`] of the newest checkpoint this machine stores
/// (its own export or one pulled from the holder); empty without one, `None` when it cannot be
/// read. Values are never logged.
async fn checkpoint_delivery_env() -> Option<std::collections::BTreeMap<String, String>> {
    let Some(newest) = crate::supervisor_checkpoint::shared().local() else {
        return Some(std::collections::BTreeMap::new());
    };
    if let Some((id, env)) = &*DELIVERY_ENV.lock().unwrap_or_else(|e| e.into_inner()) {
        if *id == newest.id {
            return Some(env.clone());
        }
    }
    let dir = crate::supervisor_checkpoint::checkpoint_dir()?;
    let path = crate::supervisor_checkpoint::CheckpointStore::new(dir).path_of(&newest.id);
    let read = ferryx_foundation::blocking::run_blocking(move || {
        let internal = |error: String| ferryx_foundation::ipc_error::IpcError::internal(error);
        let bytes = std::fs::read(&path).map_err(|error| internal(error.to_string()))?;
        ferryx_hub::hub_env::archive_delivery_env(&bytes)
            .map_err(|error| internal(error.to_string()))
    })
    .await;
    match read {
        Ok(env) => {
            *DELIVERY_ENV.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((newest.id, env.clone()));
            Some(env)
        }
        Err(error) => {
            tracing::warn!(checkpoint = %newest.id, %error, "checkpoint delivery keys were not read");
            None
        }
    }
}

/// Whether the hub and its launch inputs are published ([`publish_hub`]); false again once a
/// parked hub drops them.
pub static HUB_PUBLISHED: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(false).0);

/// The holder another machine is for `role`, as the holder link knows it; `None` when this
/// machine holds (or may hold) the lease or the holder's machine is unknown.
pub fn holder_of_role(
    role: &crate::daemon::supervisor_lease_role::Role,
    own_machine_id: &str,
) -> Option<holder_link::Holder> {
    match role {
        crate::daemon::supervisor_lease_role::Role::Standby {
            holder_machine_id: Some(id),
            holder_label,
            ..
        } if id != own_machine_id => Some(holder_link::Holder {
            machine_id: Some(id.clone()),
            label: holder_label.clone(),
        }),
        _ => None,
    }
}

/// Keeps the holder link's pairing state on the role: status reads "not paired to holder"
/// (then "paired" once a pairing attempt succeeds) while a holder is known, "no holder"
/// otherwise. A newly named holder machine (a first standby, a later B -> C move) is paired to
/// at once ([`crate::supervisor_move::pair_to_holder`]) instead of on the next periodic pull.
pub async fn follow_holder_pairing(
    roles: tokio::sync::watch::Receiver<crate::daemon::supervisor_lease_role::Role>,
    own_machine_id: String,
) {
    follow_holder_pairing_with(
        roles,
        own_machine_id,
        &holder_link::LINK,
        crate::supervisor_move::pair_to_holder,
    )
    .await;
}

/// [`follow_holder_pairing`] on `link`, pairing through `pair` once per newly named holder
/// machine; a role naming the same holder again does not pair again.
pub async fn follow_holder_pairing_with<P, PF>(
    mut roles: tokio::sync::watch::Receiver<crate::daemon::supervisor_lease_role::Role>,
    own_machine_id: String,
    link: &holder_link::HolderLink,
    mut pair: P,
) where
    P: FnMut(holder_link::Holder) -> PF,
    PF: std::future::Future<Output = ()>,
{
    let mut followed: Option<String> = None;
    loop {
        let holder = holder_of_role(&roles.borrow_and_update(), &own_machine_id);
        link.note_holder(holder.as_ref());
        let named = holder.as_ref().and_then(|holder| holder.machine_id.clone());
        if named != followed {
            followed = named;
            if let Some(holder) = holder {
                pair(holder).await;
            }
        }
        if roles.changed().await.is_err() {
            return;
        }
    }
}

/// Bumped each time a relay client is published (the gateway's start, `replace_relay`).
pub static RELAY_PUBLISHED: std::sync::LazyLock<tokio::sync::watch::Sender<u64>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// Called by the gateway right after it published a relay client in `relay_client`.
pub fn note_relay_published() {
    RELAY_PUBLISHED.send_modify(|published| *published += 1);
}

/// Binds the lease client to every relay client published after the hub started, so the hub
/// is never unleased once a relay exists: a first relay starts the client, a replaced relay
/// rebinds it (the previous client is aborted). A client that binds on standby stands the
/// running generation down through `wanted`.
pub async fn follow_relay<C, R, B, Fut>(
    mut published: tokio::sync::watch::Receiver<u64>,
    mut relay: R,
    mut bind: B,
    mut bound: Option<(Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)>,
    wanted: tokio::sync::watch::Sender<bool>,
) where
    C: Send,
    R: FnMut() -> Option<C> + Send + 'static,
    B: FnMut(C, Option<crate::daemon::supervisor_lease_client::LiveGrant>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)> + Send,
{
    while published.changed().await.is_ok() {
        let Some(client) = relay() else { continue };
        // The grant the replaced client holds now carries into the rebound one, so a relay
        // replacement never stands the holder's generation down.
        let carried = bound.as_ref().and_then(|(gate, _)| gate.live_grant());
        if let Some((_, previous)) = bound.take() {
            previous.abort();
        }
        let (gate, task) = bind(client, carried).await;
        let standby = !gate.allows_hub();
        set_lease_gate(Some(Arc::clone(&gate)));
        bound = Some((gate, task));
        if standby {
            wanted.send_replace(false);
        }
        tracing::info!(
            standby,
            carried = carried.is_some(),
            "supervisor lease client bound to the published relay"
        );
    }
}

/// Production lease client settings for the hosted bot `supervisor`. A handover successor
/// renews the lease its predecessor handed over at commit (same machine id, bot and fence)
/// instead of acquiring a new one; a handed lease of another bot is ignored by the client.
pub fn lease_client_config(
    machine_id: String,
    account: Option<String>,
    supervisor: ferryx_hub::supervisor_home::SupervisorId,
    host: &dyn HubDaemonHost,
) -> crate::daemon::supervisor_lease_client::LeaseClientConfig {
    let mut config = crate::daemon::supervisor_lease_client::LeaseClientConfig::system_for(
        machine_id, account, supervisor,
    );
    config.handed_over = host.take_handed_supervisor_lease();
    config
}

/// Wakes the checkpoint publisher when a lease client is installed.
pub static LEASE_INSTALLED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub fn lease_handle() -> Option<crate::daemon::supervisor_lease_client::SupervisorLeaseHandle> {
    let handle = slot_get(&LEASE_HANDLE);
    // A request that lost its bot must not act on the new bot's lease.
    if !admitted_is_hosted() {
        return None;
    }
    handle
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod no_holder_status_tests {
    use super::*;
    use crate::daemon::supervisor_lease_role::Role;

    /// A standby whose span and alert disagree, as a lease client's can between driver wakes
    /// or when another machine is the reporter.
    struct Standby {
        none_for: Option<std::time::Duration>,
        alert: bool,
    }

    #[async_trait]
    impl LeaseGate for Standby {
        fn allows_hub(&self) -> bool {
            false
        }
        fn current_role(&self) -> Role {
            Role::standby_unknown()
        }
        async fn try_acquire(&self) -> Option<Role> {
            Some(self.current_role())
        }
        fn no_holder_for(&self) -> Option<std::time::Duration> {
            self.none_for
        }
        fn no_holder_alert(&self) -> bool {
            self.alert
        }
    }

    /// `hub status` reports no holder exactly when the gate's alert says so, never from the
    /// span alone: status and the self-check line the alert drives always agree.
    #[test]
    fn status_reports_no_holder_from_the_alert_not_the_span() {
        let long = Some(crate::daemon::supervisor_lease_client::NO_HOLDER_ALERT_AFTER * 10);
        let status = |gate: Standby| {
            lease_status_with(
                Some(&gate as &dyn LeaseGate),
                crate::supervisor_checkpoint::PromotionStatus {
                    block_code: None,
                    block_reason: None,
                    checkpoint_id: None,
                    checkpoint_age_secs: None,
                    takeover_problem: None,
                },
            )
            .no_holder_past_ttl
        };
        assert!(!status(Standby {
            none_for: long,
            alert: false,
        }));
        assert!(status(Standby {
            none_for: None,
            alert: true,
        }));
    }

    fn unsent(id: i64, span: Option<(u64, u64)>) -> UnsentLines {
        UnsentLines {
            ids: vec![id],
            no_holder: Some((id, span)),
        }
    }

    /// The token lent to a line stays lent between its attempts and is given back after them.
    #[tokio::test(start_paused = true)]
    async fn what_an_attempt_borrows_is_kept_until_the_line_settles() {
        use ferryx_hub::readiness::LineDelivery;
        let (line, lines) = tokio::sync::watch::channel(unsent(1, None));
        let (_client, client_alive) = tokio::sync::watch::channel(true);
        let loan = Arc::new(());
        let lent = Arc::clone(&loan);
        let (tried, mut tries) = tokio::sync::mpsc::unbounded_channel();
        let retry = tokio::spawn(retry_unsent_lines(
            lines,
            client_alive,
            |_| {},
            move |id| {
                tried.send((id, Arc::strong_count(&lent))).unwrap();
                // Line 4 cannot read the checkpoint: it has no loan to give.
                let keep = (id != 4).then(|| Arc::clone(&lent));
                async move {
                    if id == 2 {
                        (LineDelivery::Delivered, keep)
                    } else {
                        (LineDelivery::Pending, keep)
                    }
                }
            },
        ));
        // Held here and by the closure; from the second attempt on also by the one before.
        assert_eq!(tries.recv().await, Some((1, 2)));
        assert_eq!(tries.recv().await, Some((1, 3)));
        assert_eq!(tries.recv().await, Some((1, 3)));
        // A newer line takes over what is lent; once it is delivered nothing is.
        line.send_replace(unsent(2, None));
        assert_eq!(tries.recv().await, Some((2, 3)));
        line.send_replace(unsent(3, None));
        assert_eq!(tries.recv().await, Some((3, 2)));
        line.send_replace(unsent(4, None));
        assert_eq!(tries.recv().await, Some((4, 3)));
        assert_eq!(tries.recv().await, Some((4, 3)));
        retry.abort();
    }

    /// The retry works on exactly the no-holder line the self-check queued: an older line that
    /// was delivered never counts. A line no transport took is posted again after 30 s, then
    /// 60 s; only once it was delivered is the lease client told. A newer line replaces it.
    #[tokio::test(start_paused = true)]
    async fn a_queued_no_holder_line_is_retried_with_backoff_until_delivered() {
        use ferryx_hub::readiness::LineDelivery;
        let (line, lines) = tokio::sync::watch::channel(unsent(3, Some((1, 100))));
        let (client, client_alive) = tokio::sync::watch::channel(true);
        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        // Row 3 (an older line) was delivered; row 7 fails twice, then goes out; row 9 at once.
        let outcomes = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            LineDelivery::Delivered,
            LineDelivery::Pending,
            LineDelivery::Pending,
            LineDelivery::Delivered,
            LineDelivery::Delivered,
        ])));
        let (delivered_tx, mut delivered) = tokio::sync::watch::channel(0u32);
        let spans = Arc::new(std::sync::Mutex::new(Vec::new()));
        let retry = tokio::spawn({
            let attempts = Arc::clone(&attempts);
            let spans = Arc::clone(&spans);
            retry_unsent_lines(
                lines,
                client_alive,
                move |span| {
                    spans.lock().unwrap().push(span);
                    delivered_tx.send_modify(|count| *count += 1);
                },
                move |id| {
                    attempts
                        .lock()
                        .unwrap()
                        .push((id, tokio::time::Instant::now()));
                    let outcome = outcomes.lock().unwrap().pop_front().unwrap();
                    async move { (outcome, Some(())) }
                },
            )
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            delivered.wait_for(|n| *n == 1),
        )
        .await
        .expect("the older line settles")
        .expect("retry alive");

        let start = tokio::time::Instant::now();
        line.send_replace(unsent(7, Some((1, 100))));
        tokio::time::timeout(
            std::time::Duration::from_secs(600),
            delivered.wait_for(|n| *n == 2),
        )
        .await
        .expect("delivered in bounded (paused) time")
        .expect("retry alive");
        let tries: Vec<_> = attempts
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| *id == 7)
            .map(|(_, at)| *at - start)
            .collect();
        assert_eq!(
            tries,
            [
                std::time::Duration::ZERO,
                UNSENT_RETRY_FIRST,
                UNSENT_RETRY_FIRST * 3
            ],
            "told only after row 7 itself went out"
        );

        line.send_replace(unsent(9, Some((2, 900))));
        tokio::time::timeout(
            std::time::Duration::from_secs(600),
            delivered.wait_for(|n| *n == 3),
        )
        .await
        .expect("delivered again in bounded (paused) time")
        .expect("retry alive");
        assert_eq!(attempts.lock().unwrap().len(), 5);
        assert_eq!(
            *spans.lock().unwrap(),
            [Some((1, 100)), Some((1, 100)), Some((2, 900))],
            "each delivery names the span its line was about"
        );
        drop(client);
        retry.await.expect("the retry ends with the lease client");
    }

    /// Every line a standby's self-check left unsent goes to the retry, a no-holder line with
    /// its span; one told already stays listed for the lease client. The same lines again start
    /// no new pass. A holder posts its own lines and keeps only one left from before.
    #[test]
    fn every_unsent_line_of_a_standby_is_kept_for_the_retry() {
        use ferryx_hub::control::LeaseRole;
        use ferryx_hub::readiness::SelfCheckLines;
        let facts = |role, no_holder_past_ttl: bool| ferryx_hub::readiness::BootFacts {
            owner_missing: None,
            workspace: Ok(()),
            lease: Some(ferryx_hub::control::LiveLease {
                role,
                no_holder_past_ttl,
                ..Default::default()
            }),
            no_holder_span: no_holder_past_ttl.then_some((1, 100)),
        };
        let found = |line, unsent: &[i64]| SelfCheckLines {
            line,
            unsent: unsent.to_vec(),
            queued: None,
        };
        let (slot, mut lines) = tokio::sync::watch::channel(UnsentLines::default());
        let no_holder = facts(LeaseRole::Standby, true);
        let standby = facts(LeaseRole::Standby, false);
        let holder = facts(LeaseRole::Holder, false);
        let told = Some((11, Some((1, 100))));
        note_self_check_lines_on(&slot, &no_holder, &found(Some(11), &[11]));
        assert_eq!(*lines.borrow_and_update(), unsent(11, Some((1, 100))));
        // The same line again, unsent or delivered.
        note_self_check_lines_on(&slot, &no_holder, &found(Some(11), &[11]));
        note_self_check_lines_on(&slot, &no_holder, &found(Some(11), &[]));
        assert!(!lines.has_changed().unwrap());
        // What else failed in the same span is a line of its own.
        note_self_check_lines_on(&slot, &no_holder, &found(Some(11), &[12]));
        assert_eq!(lines.borrow_and_update().ids, [11, 12]);
        assert_eq!(slot.borrow().no_holder, told);
        note_self_check_lines_on(&slot, &standby, &found(Some(13), &[13]));
        let kept = lines.borrow_and_update().clone();
        assert_eq!((kept.ids, kept.no_holder), (vec![13], None));
        note_self_check_lines_on(&slot, &holder, &found(None, &[13]));
        assert!(!lines.has_changed().unwrap());
        note_self_check_lines_on(&slot, &holder, &found(Some(14), &[14]));
        assert_eq!(*lines.borrow_and_update(), UnsentLines::default());
    }

    /// A machine with any Slack delivery setting of its own (the gateway secrets file
    /// included) takes none from its checkpoint; one with none takes them all. An empty Slack
    /// home falls back to the checkpoint's home channel, else its owner's DM.
    #[test]
    fn a_standby_with_any_local_slack_setting_takes_no_checkpoint_keys() {
        use ferryx_hub::chat::session::SessionKey;
        let checkpoint = std::collections::BTreeMap::from([
            ("SLACK_BOT_TOKEN".to_owned(), "xoxb-ck".to_owned()),
            ("SLACK_HOME_CHANNEL".to_owned(), "CHOME".to_owned()),
            ("FERRYX_HUB_SLACK_OWNER".to_owned(), "UOWNER".to_owned()),
        ]);
        let home_dir = std::path::Path::new("/home/owner");
        let secrets = home_dir.join(".ferryx/hub/secrets/slack-bot-token");
        let none = |_: &str| None::<String>;
        let no_file = |_: &std::path::Path| None::<String>;
        assert!(!slack_delivery_set_locally(
            none,
            no_file,
            Some(home_dir),
            false
        ));
        assert!(
            slack_delivery_set_locally(
                none,
                |path: &std::path::Path| (path == secrets).then(|| "xoxb-local".to_owned()),
                Some(home_dir),
                false
            ),
            "the gateway secrets file is a local token"
        );
        assert!(slack_delivery_set_locally(
            |key: &str| (key == "SLACK_HOME_CHANNEL").then(|| "CMINE".to_owned()),
            no_file,
            Some(home_dir),
            false
        ));
        assert!(slack_delivery_set_locally(
            |key: &str| (key == "FERRYX_HUB_SLACK_OWNER_FILE").then(|| "/x".to_owned()),
            no_file,
            Some(home_dir),
            false
        ));
        assert!(slack_delivery_set_locally(
            none,
            no_file,
            Some(home_dir),
            true
        ));

        let empty = SessionKey::new("slack", None::<String>, "", None::<String>, "");
        let home = home_with_fallback(empty.clone(), &checkpoint);
        assert_eq!(
            (home.channel_id.as_str(), home.user_id.as_str()),
            ("CHOME", "UOWNER")
        );
        let owner_only = std::collections::BTreeMap::from([(
            "FERRYX_HUB_SLACK_OWNER".to_owned(),
            "UOWNER".to_owned(),
        )]);
        assert_eq!(home_with_fallback(empty, &owner_only).channel_id, "UOWNER");
        let own = SessionKey::new("slack", None::<String>, "CMINE", None::<String>, "UME");
        assert_eq!(home_with_fallback(own.clone(), &checkpoint), own);
    }
}
