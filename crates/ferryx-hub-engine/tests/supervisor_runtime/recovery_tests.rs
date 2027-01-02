//! Deterministic recovery tests: a fake clock the test moves, a fake `SessionControl` whose
//! sends script the session's typed agent events (never screen text), an in-memory action log.
//! Nothing sleeps or waits on time.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Mutex;

use sqlx::SqlitePool;

use async_trait::async_trait;
use ferryx_hub_core::error::{HubError, Result};
use ferryx_hub_engine::supervisor::health::SessionHealthClassifier;
use ferryx_hub_engine::supervisor::panel_contract::ActionLog;
use ferryx_hub_engine::supervisor::panel_contract::Escalation;
use ferryx_hub_engine::supervisor::panel_contract::RuleStore;
use ferryx_hub_engine::supervisor::panel_contract::SessionControl;
use ferryx_hub_engine::supervisor::panel_contract::SessionRef;
use ferryx_hub_engine::supervisor::panel_contract::{
    default_rules, ActionEntry, ActionKind, EvidenceRef, FleetSession, HealthKind, RuleKind,
    StandingRule,
};
use ferryx_hub_engine::supervisor::recovery::*;
use ferryx_hub_engine::supervisor::session_tools::FleetSource;
use std::sync::Arc;

const T0: i64 = 1_800_000_000_000;
const MIN: i64 = 60_000;

struct NoopWake;
#[async_trait]
impl ferryx_hub_engine::supervisor::wakes::WakeHandler for NoopWake {
    async fn handle(
        &self,
        _turn: &ferryx_hub_engine::supervisor::wakes::WakeTurn,
    ) -> ferryx_hub_engine::supervisor::wakes::WakeAck {
        ferryx_hub_engine::supervisor::wakes::WakeAck::Done
    }
}

struct FakeClock(AtomicI64);
impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct PersistedPause {
    pool: SqlitePool,
    alerts: Mutex<HashSet<SessionRef>>,
}
#[async_trait]
impl PauseGate for PersistedPause {
    async fn paused(&self) -> bool {
        false
    }
    async fn lane_paused(&self, lane: &str) -> bool {
        ferryx_hub_engine::supervisor::hold::lane_held(&self.pool, lane)
            .await
            .unwrap_or(true)
    }
    async fn observe_held(&self, session: &FleetSession) -> bool {
        let first = ferryx_hub_engine::supervisor::hold::observe(&self.pool, session)
            .await
            .expect("observe failed");
        if first {
            self.alerts
                .lock()
                .unwrap()
                .insert(session.session_ref.clone());
        }
        first
    }
    async fn overseen(&self, session: &SessionRef) -> bool {
        ferryx_hub_engine::supervisor::hold::session_overseen(&self.pool, session)
            .await
            .unwrap()
    }
}

struct Pause(AtomicBool);
#[async_trait]
impl PauseGate for Pause {
    async fn paused(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct Log {
    rows: Mutex<Vec<ActionEntry>>,
    writes: Mutex<usize>,
}
#[async_trait]
impl ActionLog for Log {
    async fn upsert_incident(&self, entry: ActionEntry) -> Result<ActionEntry> {
        *self.writes.lock().unwrap() += 1;
        let mut rows = self.rows.lock().unwrap();
        match rows
            .iter_mut()
            .find(|r| r.incident_key == entry.incident_key)
        {
            Some(row) => *row = entry.clone(),
            None => rows.push(entry.clone()),
        }
        Ok(entry)
    }
    async fn list_today(&self, _since_ms: i64) -> Result<Vec<ActionEntry>> {
        Ok(self.rows.lock().unwrap().clone())
    }
    async fn mark_undone(&self, _id: i64, _now_ms: i64) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Rules(Mutex<Vec<StandingRule>>);
#[async_trait]
impl RuleStore for Rules {
    async fn list(&self) -> Result<Vec<StandingRule>> {
        let mut rules = default_rules();
        for over in self.0.lock().unwrap().iter() {
            match rules.iter_mut().find(|r| r.kind == over.kind) {
                Some(rule) => rule.params = over.params.clone(),
                None => rules.push(over.clone()),
            }
        }
        Ok(rules)
    }
    async fn upsert(&self, _rule: StandingRule) -> Result<StandingRule> {
        Err(HubError::message("read-only"))
    }
}

#[derive(Default)]
struct Cards {
    opened: Mutex<Vec<Escalation>>,
    resolved: Mutex<Vec<SessionRef>>,
}
impl RecoveryEscalations for Cards {
    fn open(&self, escalation: Escalation) {
        self.opened.lock().unwrap().push(escalation);
    }
    fn resolve(&self, session: &SessionRef) {
        self.resolved.lock().unwrap().push(session.clone());
    }
}

/// One session's typed agent-event stream: its newest sequence and the fault its newest report
/// carries (the agent's own error/quota report, as the daemon puts it in `health`).
#[derive(Default, Clone)]
struct Stream {
    seq: u64,
    reported_at_ms: Option<i64>,
    fault: Option<HealthKind>,
    fault_id: Option<String>,
    fault_at_ms: Option<i64>,
}

/// The typed fault a scripted report stands for. The fixtures name faults the way an agent's
/// own error report would (`429 ... try again in 3 minutes`, `502 Bad Gateway`); the session's
/// screen is never read by recovery.
fn typed_fault_of(report: &str, now: i64) -> Option<HealthKind> {
    let lower = report.to_ascii_lowercase();
    if ["429", "usage limit", "rate limit", "quota"]
        .iter()
        .any(|m| lower.contains(m))
    {
        return Some(HealthKind::Quota {
            reset_at_ms: ferryx_hub_engine::supervisor::health::reset_at_from_text(report, now),
        });
    }
    if ["502", "503", "bad gateway", "overloaded"]
        .iter()
        .any(|m| lower.contains(m))
    {
        let status = ["502", "503"]
            .iter()
            .find(|code| lower.contains(*code))
            .map(|code| code.parse().unwrap());
        return Some(HealthKind::UpstreamError { status });
    }
    None
}

/// Scripted agents: while `up` is false a send produces another typed fault report, else a
/// typed working event. A typed fault stays the session's report until a later event.
#[derive(Default)]
struct World {
    streams: Mutex<HashMap<SessionRef, Stream>>,
    clock: Mutex<Option<Arc<FakeClock>>>,
    /// Sessions whose typed stream is unavailable right now (observe-only this pass).
    unreadable: Mutex<HashSet<SessionRef>>,
    /// While set, `send` fails (nothing typed).
    fail_send: AtomicBool,
    /// Sessions nothing can be sent to.
    refuses: Mutex<HashSet<SessionRef>>,
    /// Sessions whose provider stays down although `up` is set.
    down: Mutex<HashSet<SessionRef>>,
    up: AtomicBool,
    /// While set, a send produces no typed event at all.
    mute: AtomicBool,
    /// While set, a send only redraws the screen (a spinner): no typed event reaches the hub.
    spinner: AtomicBool,
    ops: Mutex<Vec<String>>,
    error: Mutex<String>,
}
impl World {
    fn now(&self) -> i64 {
        self.clock
            .lock()
            .unwrap()
            .as_ref()
            .map_or(T0, |clock| clock.now_ms())
    }
    /// One typed event of `session`: a fault report when `report` names one, else activity.
    fn push(&self, session: &SessionRef, report: &str) {
        let now = self.now();
        let fault = typed_fault_of(report, now);
        let mut streams = self.streams.lock().unwrap();
        let stream = streams.entry(session.clone()).or_default();
        stream.seq += 1;
        stream.reported_at_ms = Some(now);
        stream.fault_id = fault.is_some().then(|| format!("turn-{}", stream.seq));
        stream.fault_at_ms = fault.is_some().then_some(now);
        stream.fault = fault;
    }
    /// The daemon publishes `session` again though its agent reported nothing: a lease renewal,
    /// a repaint or a read mark.
    fn republish(&self, session: &SessionRef) {
        let mut streams = self.streams.lock().unwrap();
        streams.entry(session.clone()).or_default().seq += 1;
    }
    /// What the newest report of `session` says of its fault: the id and when it happened.
    fn name_fault(&self, session: &SessionRef, id: Option<&str>, at_ms: Option<i64>) {
        let mut streams = self.streams.lock().unwrap();
        let stream = streams.get_mut(session).unwrap();
        stream.fault_id = id.map(str::to_owned);
        stream.fault_at_ms = at_ms;
    }
    fn ops(&self) -> Vec<String> {
        self.ops.lock().unwrap().clone()
    }
    fn sends_to(&self, r: &SessionRef) -> usize {
        let want = format!("send {r} continue");
        self.ops().iter().filter(|op| **op == want).count()
    }
    /// The fleet entry as the daemon lists it: typed provenance and the newest typed report.
    fn overlay(&self, mut session: FleetSession) -> FleetSession {
        let streams = self.streams.lock().unwrap();
        let stream = streams
            .get(&session.session_ref)
            .cloned()
            .unwrap_or_default();
        if self
            .unreadable
            .lock()
            .unwrap()
            .contains(&session.session_ref)
            || stream.seq == 0
        {
            session.event_sequence = None;
        } else {
            session.event_sequence = Some(stream.seq);
        }
        session.agent_reported_at_ms = stream.reported_at_ms;
        session.output_at_ms = session.output_at_ms.max(stream.reported_at_ms);
        if session.health.is_none() || stream.fault.is_some() {
            session.health = stream.fault;
            session.fault_id = stream.fault_id;
            session.fault_at_ms = stream.fault_at_ms;
        }
        session.updated_at_ms = self.now();
        session
    }
}
#[async_trait]
impl SessionControl for World {
    async fn stop(&self, session: &SessionRef) -> Result<()> {
        self.ops.lock().unwrap().push(format!("stop {session}"));
        Ok(())
    }
    async fn send(&self, session: &SessionRef, text: &str) -> Result<()> {
        if self.fail_send.load(Ordering::SeqCst) || self.refuses.lock().unwrap().contains(session) {
            return Err(HubError::message("send failed"));
        }
        let n = {
            let mut ops = self.ops.lock().unwrap();
            ops.push(format!("send {session} {text}"));
            ops.len()
        };
        if self.mute.load(Ordering::SeqCst) || self.spinner.load(Ordering::SeqCst) {
            return Ok(());
        }
        let down = self.down.lock().unwrap().contains(session);
        let report = if self.up.load(Ordering::SeqCst) && !down {
            format!("continuing the work ({n})")
        } else {
            format!("{} ({n})", self.error.lock().unwrap())
        };
        self.push(session, &report);
        Ok(())
    }
    async fn answer(
        &self,
        _: &SessionRef,
        _: &str,
        _: Option<&str>,
        _: usize,
    ) -> Result<Option<String>> {
        Ok(None)
    }
    async fn read_tail(&self, _session: &SessionRef, _lines: usize) -> Result<String> {
        panic!("recovery must never read a screen tail");
    }
}

struct Fleet(Mutex<Vec<FleetSession>>, Arc<World>);
#[async_trait]
impl FleetSource for Fleet {
    async fn list(&self) -> Result<Vec<FleetSession>> {
        let sessions = self.0.lock().unwrap().clone();
        Ok(sessions.into_iter().map(|s| self.1.overlay(s)).collect())
    }
}

fn session(
    host: &str,
    id: &str,
    agent: &str,
    state: &str,
    source: &str,
    changed: i64,
) -> FleetSession {
    FleetSession {
        session_ref: SessionRef::new(host, id),
        host_id: host.to_owned(),
        host_label: host.to_owned(),
        title: format!("work {id}"),
        cwd: "/nonexistent/recovery".to_owned(),
        agent: agent.to_owned(),
        state: state.to_owned(),
        state_source: source.to_owned(),
        screen_readable: true,
        event_sequence: None,
        fault_id: None,
        fault_at_ms: None,
        conversation_id: None,
        agent_reported_at_ms: None,
        agent_released: Some(false),
        agent_present: Some(true),
        output_at_ms: Some(changed),
        screen_working: Some(state == "working"),
        state_since_ms: Some(changed),
        screen_changed_at_ms: Some(changed),
        pending_prompt: None,
        last_assistant_line: None,
        updated_at_ms: changed,
        stale: false,
        health: None,
        attention: None,
        reason: None,
        branch: None,
        episode_id: None,
        completed_at_ms: None,
        turn_duration_ms: None,
        last_seen_at_ms: None,
        lease_expires_at_ms: None,
        outcome: None,
        workspace_id: None,
        settled_at_ms: None,
        snooze_until_ms: None,
        triage_revision: None,
        last_action: None,
        summary_text: None,
        summary_updated_at_ms: None,
        summary_stale: None,
        account_id: None,
        account_label: None,
        host_resource_ref: None,
        delivery_state: None,
        draft_held: None,
        unsupervised: None,
    }
}

struct Rig {
    sched: Arc<RecoveryScheduler>,
    fleet: Arc<Fleet>,
    rules: Arc<Rules>,
    refs: Vec<SessionRef>,
    clock: Arc<FakeClock>,
    pause: Arc<Pause>,
    log: Arc<Log>,
    cards: Arc<Cards>,
    world: Arc<World>,
}

fn rig(sessions: Vec<FleetSession>, initial_tail: &str) -> Rig {
    rig_with(
        sessions,
        initial_tail,
        Arc::new(Log::default()),
        Arc::new(FakeClock(AtomicI64::new(T0))),
    )
}

/// A rig over an existing log and clock: a second scheduler over the first one's rows is a
/// restarted daemon.
fn rig_with(
    sessions: Vec<FleetSession>,
    initial_tail: &str,
    log: Arc<Log>,
    clock: Arc<FakeClock>,
) -> Rig {
    let world = Arc::new(World::default());
    *world.clock.lock().unwrap() = Some(clock.clone());
    *world.error.lock().unwrap() = initial_tail.lines().last().unwrap_or("").to_owned();
    // Every session starts with one typed report already on record: the old one, which
    // recovery must never act on.
    for s in &sessions {
        world.push(&s.session_ref, initial_tail.lines().last().unwrap_or(""));
    }
    let pause = Arc::new(Pause(AtomicBool::new(false)));
    let cards = Arc::new(Cards::default());
    let rules = Arc::new(Rules::default());
    let refs: Vec<SessionRef> = sessions.iter().map(|s| s.session_ref.clone()).collect();
    let fleet = Arc::new(Fleet(Mutex::new(sessions), world.clone()));
    let sched = Arc::new(RecoveryScheduler::new(RecoveryDeps {
        fleet: fleet.clone(),
        control: world.clone(),
        rules: rules.clone(),
        log: log.clone(),
        classifier: Arc::new(SessionHealthClassifier),
        clock: clock.clone(),
        pause: pause.clone(),
        escalations: cards.clone(),
    }));
    Rig {
        sched,
        rules,
        fleet,
        refs,
        clock,
        pause,
        log,
        cards,
        world,
    }
}

impl Rig {
    fn set_rule(&self, kind: RuleKind, params: serde_json::Value) {
        self.rules.0.lock().unwrap().push(StandingRule {
            id: 99,
            scope: Default::default(),
            kind,
            params,
            created_from_message_id: None,
            created_at_ms: 0,
        });
    }
    /// A fresh typed fault report arrives from every session after the baseline pass (the
    /// initial report is old, which recovery must never act on).
    fn outbreak(&self, line: &str) {
        for r in &self.refs {
            self.world.push(r, line);
        }
    }
    async fn step(&self, by_ms: i64) {
        self.clock.0.fetch_add(by_ms, Ordering::SeqCst);
        self.sched.tick().await;
    }
    fn rows(&self) -> Vec<ActionEntry> {
        self.log.rows.lock().unwrap().clone()
    }
    fn opened(&self) -> Vec<Escalation> {
        self.cards.opened.lock().unwrap().clone()
    }
}

const BAD_GATEWAY: &str = "API Error: 502 Bad Gateway";

fn four_claude_sessions() -> Vec<FleetSession> {
    (1..=4)
        .map(|n| {
            session(
                "mac-2",
                &format!("s{n}"),
                "claude",
                "working",
                "provider",
                T0,
            )
        })
        .collect()
}

/// Steps the clock in 30 s passes for `total_ms`; returns the clock time of every pass that
/// sent something, and asserts no card opened.
async fn outage_without_card(rig: &Rig, total_ms: i64) -> Vec<i64> {
    let mut send_times = Vec::new();
    let mut elapsed = 0;
    while elapsed < total_ms {
        let before = rig.world.ops().len();
        rig.step(30_000).await;
        elapsed += 30_000;
        if rig.world.ops().len() > before {
            send_times.push(rig.clock.0.load(Ordering::SeqCst));
        }
        assert!(
            rig.opened().is_empty(),
            "no card while handling, at +{elapsed} ms"
        );
    }
    send_times
}

#[tokio::test]
async fn a_twenty_minute_outage_resumes_all_four_sessions_with_one_row_and_no_card() {
    // Plan todo 4 / F1: a proxy outage exactly as long as the budget. Every retry inside it
    // fails, and the last one started before the deadline: the next retry must still run.
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    let probes = outage_without_card(&rig, BUDGET_MS).await;
    assert_eq!(
        probes.len(),
        4,
        "backoff 1, 2, 5, 10 min inside the outage: {probes:?}"
    );
    assert!(probes.iter().all(|at| *at < T0 + BUDGET_MS), "{probes:?}");
    rig.world.up.store(true, Ordering::SeqCst);
    // The next scheduled retry (10 min after the last failure) resumes everyone.
    let mut closed_at = None;
    for _ in 0..40 {
        rig.step(30_000).await;
        assert!(rig.opened().is_empty(), "no card after the outage ended");
        if rig.rows().iter().any(|row| !row.live) {
            closed_at = Some(rig.clock.0.load(Ordering::SeqCst));
            break;
        }
    }
    let closed_at = closed_at.expect("the incident closed after the outage");
    assert!(
        closed_at <= T0 + 35 * MIN,
        "resumed at the next retry: +{} ms",
        closed_at - T0
    );
    for n in 1..=4 {
        let r = SessionRef::new("mac-2", &format!("s{n}"));
        assert!(rig.world.sends_to(&r) >= 1, "{r} was resumed");
    }
    assert!(rig
        .world
        .ops()
        .iter()
        .all(|op| op.starts_with("send ") && op.ends_with(" continue")));
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Resumed);
    assert!(!rows[0].live);
    assert_eq!(rows[0].evidence.len(), 4);
    assert!(
        rows[0].evidence.iter().all(|e| e.kind == "session"),
        "a session ref is not relabelled as a delivery event: {:?}",
        rows[0].evidence
    );
    assert!(rig.opened().is_empty(), "no card, no push");
    assert!(rig.cards.resolved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_outage_past_the_budget_escalates_once_with_a_recommendation() {
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    let deadline = T0 + BUDGET_MS;
    // The budget alone never escalates: the card follows the failure of the first retry
    // that started at or after the deadline, and only once.
    let mut sends = Vec::new();
    let mut card_at = None;
    for _ in 0..120 {
        let before = rig.world.ops().len();
        rig.step(30_000).await;
        let now = rig.clock.0.load(Ordering::SeqCst);
        if rig.world.ops().len() > before {
            sends.push(now);
        }
        if card_at.is_none() && !rig.opened().is_empty() {
            card_at = Some(now);
        }
    }
    let card_at = card_at.expect("a persistent outage escalates");
    let first_late = *sends
        .iter()
        .find(|at| **at >= deadline)
        .expect("a post-deadline retry");
    assert!(
        card_at > first_late,
        "card at +{} ms, before the post-deadline retry at +{} ms",
        card_at - T0,
        first_late - T0
    );
    assert_eq!(
        sends
            .iter()
            .filter(|at| **at < card_at && **at >= deadline)
            .count(),
        1,
        "escalated after the first post-deadline retry failed: {sends:?}"
    );
    let opened = rig.opened();
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0].recommended_index, Some(0));
    assert_eq!(opened[0].prompt.options[0], "Keep retrying");
    assert!(!opened[0].reason.is_empty());
    assert!(
        opened[0].prompt.question.contains("20 minutes"),
        "{:?}",
        opened[0].prompt.question
    );
    assert_eq!(rig.rows().len(), 1);
    assert_eq!(rig.rows()[0].kind, ActionKind::Escalated);
    assert!(
        rig.rows()[0].summary.contains("outlasted the retry budget"),
        "{:?}",
        rig.rows()
    );
}

/// Marks every session of the rig stale (its host stopped answering) or fresh again.
fn set_stale(rig: &Rig, stale: bool) {
    for s in rig.fleet.0.lock().unwrap().iter_mut() {
        s.stale = stale;
    }
}

#[tokio::test]
async fn an_outage_that_also_hides_the_sessions_escalates_once_past_the_budget() {
    // N1: the host hangs right after the outage starts, so its sessions stay listed but are
    // never observed and no retry can be sent. The retries that fall due still fail, so the
    // incident escalates once after the deadline instead of staying live forever.
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    set_stale(&rig, true);
    let mut card_at = None;
    for _ in 0..120 {
        rig.step(30_000).await;
        if card_at.is_none() && !rig.opened().is_empty() {
            card_at = Some(rig.clock.0.load(Ordering::SeqCst));
        }
    }
    let card_at = card_at.expect("a persistent unobservable outage escalates");
    assert!(
        card_at >= T0 + BUDGET_MS,
        "not before the budget: +{} ms",
        card_at - T0
    );
    assert!(
        card_at <= T0 + 30 * MIN,
        "at the first retry due past the budget: +{} ms",
        card_at - T0
    );
    assert_eq!(
        rig.opened().len(),
        1,
        "exactly one card: {:?}",
        rig.opened()
    );
    assert!(
        rig.world.ops().is_empty(),
        "nothing sent blind: {:?}",
        rig.world.ops()
    );
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Escalated);
    // "Keep retrying" starts a fresh budget: no card until a retry past the new deadline
    // could not be tried either.
    let card = rig.opened().remove(0);
    rig.sched
        .answer_card(&card.prompt.prompt_id, 0)
        .await
        .unwrap();
    let answered_at = rig.clock.0.load(Ordering::SeqCst);
    let mut second_at = None;
    for _ in 0..120 {
        rig.step(30_000).await;
        if second_at.is_none() && rig.opened().len() > 1 {
            second_at = Some(rig.clock.0.load(Ordering::SeqCst));
        }
    }
    let second_at = second_at.expect("the outage outlasted the new budget too");
    assert!(
        second_at >= answered_at + BUDGET_MS,
        "fresh budget: +{} ms",
        second_at - answered_at
    );
    assert_eq!(rig.opened().len(), 2, "{:?}", rig.opened());
    assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
}

#[tokio::test]
async fn a_hidden_outage_that_ends_inside_the_budget_resumes_without_a_card() {
    // The unobservable passes count as failed tries, but only one past the deadline
    // escalates: a host that hangs and comes back inside the budget gets the next retry.
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    set_stale(&rig, true);
    outage_without_card(&rig, 18 * MIN).await;
    assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
    set_stale(&rig, false);
    rig.world.up.store(true, Ordering::SeqCst);
    let mut closed = false;
    for _ in 0..40 {
        rig.step(30_000).await;
        assert!(rig.opened().is_empty(), "no card after the host came back");
        if rig.rows().iter().any(|row| !row.live) {
            closed = true;
            break;
        }
    }
    assert!(closed, "the incident closed: {:?}", rig.rows());
    assert_eq!(rig.rows()[0].kind, ActionKind::Resumed, "{:?}", rig.rows());
    for r in &rig.refs {
        assert!(rig.world.sends_to(r) >= 1, "{r} was resumed");
    }
}

#[tokio::test]
async fn a_resume_that_can_never_be_judged_escalates_once_past_the_budget() {
    // N1, the other shape: a resume was sent, then the terminal became unreadable for good,
    // so the send is never judged and no further retry can be tried.
    let rig = rig(vec![provider_working(T0)], BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    rig.step(60_000).await;
    let s1 = SessionRef::new("mac-2", "s1");
    assert_eq!(rig.world.sends_to(&s1), 1, "{:?}", rig.world.ops());
    rig.world.unreadable.lock().unwrap().insert(s1.clone());
    for _ in 0..120 {
        rig.step(30_000).await;
    }
    assert_eq!(
        rig.opened().len(),
        1,
        "exactly one card: {:?}",
        rig.opened()
    );
    assert_eq!(
        rig.world.sends_to(&s1),
        1,
        "nothing resent blind: {:?}",
        rig.world.ops()
    );
}

#[tokio::test]
async fn a_429_waits_for_the_reset_and_never_rereads_old_output() {
    let rig = rig(
        vec![session("mac-2", "s1", "claude", "working", "provider", T0)],
        "Usage limit reached. Try again in 3 minutes",
    );
    rig.world.up.store(true, Ordering::SeqCst);
    rig.sched.tick().await;
    rig.outbreak("Usage limit reached. Try again in 3 minutes");
    rig.sched.tick().await;
    rig.step(2 * MIN).await;
    assert!(rig.world.ops().is_empty(), "still before the reset");
    rig.step(61_000).await;
    assert_eq!(rig.world.ops(), vec!["send mac-2:s1 continue".to_owned()]);
    // The old limit line is still in the scrollback; only fresh lines are read.
    rig.step(31_000).await;
    rig.step(31_000).await;
    assert_eq!(
        rig.world.ops().len(),
        1,
        "the old 429 line was not read twice"
    );
    let rows = rig.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, ActionKind::Resumed);
    assert!(rig.opened().is_empty());
}

#[tokio::test]
async fn a_session_that_starts_after_the_first_pass_already_at_its_429_resumes_at_the_reset() {
    // F1: the hub is watching; a new session hits its limit before the next pass lists it.
    let rig = rig(Vec::new(), "");
    rig.world.up.store(true, Ordering::SeqCst);
    rig.sched.tick().await;
    let late = session("naver", "q1", "claude", "idle", "provider", T0 + 5_000);
    rig.world
        .push(&late.session_ref, "Working on quota-1 (turn 1)");
    rig.world.push(
        &late.session_ref,
        "API Error: 429 Too Many Requests - Usage limit reached. Try again in 3 minutes",
    );
    rig.fleet.0.lock().unwrap().push(late);
    rig.step(15_000).await;
    rig.step(2 * MIN).await;
    assert!(rig.world.ops().is_empty(), "still before the reset");
    rig.step(MIN).await;
    assert_eq!(rig.world.ops(), vec!["send naver:q1 continue".to_owned()]);
    rig.step(61_000).await;
    rig.step(31_000).await;
    assert_eq!(rig.world.ops().len(), 1, "resumed once");
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Resumed);
    assert!(!rows[0].live);
    assert!(rig.opened().is_empty());
}

#[tokio::test]
async fn a_repeated_stall_cancels_and_resumes_once_then_escalates_once() {
    let stalled = session(
        "mac-2",
        "s1",
        "claude",
        "working",
        "provider",
        T0 - 10 * MIN,
    );
    let rig = rig(vec![stalled], "thinking...");
    rig.sched.tick().await;
    rig.step(MIN).await;
    assert!(
        rig.world.ops().is_empty(),
        "the typed clock starts at first sight"
    );
    rig.step(4 * MIN).await;
    assert_eq!(
        rig.world.ops(),
        vec![
            "stop mac-2:s1".to_owned(),
            "send mac-2:s1 continue".to_owned()
        ]
    );
    assert!(rig.opened().is_empty());
    for _ in 0..30 {
        rig.step(30_000).await;
    }
    assert_eq!(rig.world.ops().len(), 2, "resumed once only");
    let opened = rig.opened();
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert!(opened[0]
        .recommended_index
        .is_some_and(|index| index < opened[0].prompt.options.len()));
    assert!(!opened[0].reason.is_empty());
    assert_eq!(rig.rows().len(), 1);
}

#[tokio::test]
async fn pause_stops_every_recovery_action() {
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.pause.0.store(true, Ordering::SeqCst);
    rig.world.up.store(true, Ordering::SeqCst);
    let writes = *rig.log.writes.lock().unwrap();
    for _ in 0..80 {
        rig.step(30_000).await;
    }
    assert!(rig.world.ops().is_empty());
    assert!(rig.opened().is_empty());
    assert_eq!(
        *rig.log.writes.lock().unwrap(),
        writes,
        "no row written while paused"
    );
}

#[tokio::test]
async fn an_unknown_agent_is_refused_with_a_typed_error_and_nothing_is_sent() {
    assert_eq!(
        resume_for("aider"),
        Err(Refusal::UnknownAgent {
            agent: "aider".to_owned()
        })
    );
    let rig = rig(
        vec![session("mac-2", "s1", "aider", "working", "provider", T0)],
        BAD_GATEWAY,
    );
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    for _ in 0..40 {
        rig.step(30_000).await;
    }
    assert!(rig.world.ops().is_empty(), "no guessed resume key");
    assert_eq!(rig.opened().len(), 1);
    assert_eq!(rig.rows().len(), 1);
    assert_eq!(rig.rows()[0].kind, ActionKind::Escalated);
}

#[tokio::test]
async fn an_error_already_in_the_scrollback_at_startup_drives_no_recovery() {
    // Idle sessions, so a quiet typed stream is no stall: only the old fault could act.
    let idle = four_claude_sessions()
        .into_iter()
        .map(|mut s| {
            s.state = "idle".into();
            s
        })
        .collect();
    let rig = rig(idle, BAD_GATEWAY);
    for _ in 0..60 {
        rig.step(30_000).await;
    }
    assert!(rig.world.ops().is_empty(), "old scrollback is not news");
    assert!(rig.rows().is_empty());
    assert!(rig.opened().is_empty());
}

#[tokio::test]
async fn a_session_that_lost_its_baseline_does_not_replay_its_old_fault() {
    let rig = rig(
        vec![session("mac-2", "s1", "claude", "idle", "provider", T0)],
        BAD_GATEWAY,
    );
    rig.sched.tick().await;
    let kept = rig.fleet.0.lock().unwrap().clone();
    // The session leaves the fleet (baseline lost) and comes back with the same scrollback.
    rig.fleet.0.lock().unwrap().clear();
    rig.step(30_000).await;
    *rig.fleet.0.lock().unwrap() = kept;
    for _ in 0..60 {
        rig.step(30_000).await;
    }
    assert!(rig.world.ops().is_empty());
    assert!(rig.rows().is_empty());
}

#[tokio::test]
async fn a_repaint_or_read_mark_never_makes_an_old_fault_news() {
    let rig = rig(
        vec![session("mac-2", "s1", "claude", "idle", "provider", T0)],
        BAD_GATEWAY,
    );
    rig.sched.tick().await;
    for _ in 0..10 {
        rig.world.republish(&rig.refs[0]);
        rig.step(30_000).await;
    }
    assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
    assert!(rig.rows().is_empty(), "{:?}", rig.rows());
    // The same error from a later turn is a new fault.
    rig.outbreak(BAD_GATEWAY);
    rig.step(30_000).await;
    assert_eq!(rig.rows().len(), 1, "{:?}", rig.rows());
}

/// `claude --resume` on a conversation that failed before, in a pane opened while the hub runs.
/// An older peer cannot say when its turn failed, and its fault is not acted on either.
#[tokio::test]
async fn a_failure_from_before_the_session_started_is_never_resumed() {
    for id in [Some("old-turn"), None] {
        let rig = rig(Vec::new(), "");
        rig.sched.tick().await;
        let reopened = session("naver", "q1", "claude", "idle", "provider", T0 + 5_000);
        let r = reopened.session_ref.clone();
        rig.world.push(&r, BAD_GATEWAY);
        rig.world.name_fault(&r, id, None);
        rig.fleet.0.lock().unwrap().push(reopened);
        for _ in 0..10 {
            rig.step(30_000).await;
            rig.world.republish(&r);
        }
        assert!(rig.world.ops().is_empty(), "{id:?}: {:?}", rig.world.ops());
        assert!(rig.rows().is_empty(), "{id:?}: {:?}", rig.rows());
        // A turn it runs itself and that fails is news.
        rig.world.push(&r, BAD_GATEWAY);
        rig.step(30_000).await;
        assert_eq!(rig.rows().len(), 1, "{id:?}: {:?}", rig.rows());
    }
}

/// A fault from before the baseline whose id is readable only later: the transcript could not be
/// read at first, or the session's host was upgraded while the hub ran.
#[tokio::test]
async fn an_old_fault_that_gains_its_id_later_is_not_news() {
    for (report, at_ms) in [("done", Some(T0 - 1)), (BAD_GATEWAY, None)] {
        let rig = rig(
            vec![session("mac-2", "s1", "claude", "idle", "provider", T0 - 1)],
            report,
        );
        let r = &rig.refs[0];
        rig.world.name_fault(r, None, None);
        rig.sched.tick().await;
        rig.world.push(r, BAD_GATEWAY);
        rig.world.name_fault(r, Some("old-turn"), at_ms);
        for _ in 0..10 {
            rig.step(30_000).await;
            rig.world.republish(r);
        }
        assert!(
            rig.world.ops().is_empty(),
            "{report}: {:?}",
            rig.world.ops()
        );
        assert!(rig.rows().is_empty(), "{report}: {:?}", rig.rows());
    }
}

#[tokio::test]
async fn a_resume_that_only_repaints_is_silence_not_recovery() {
    for fault in [BAD_GATEWAY, "Usage limit reached. Try again in 1 minutes"] {
        let rig = rig(
            vec![session("mac-2", "s1", "claude", "idle", "provider", T0)],
            fault,
        );
        rig.world.mute.store(true, Ordering::SeqCst);
        rig.sched.tick().await;
        rig.outbreak(fault);
        rig.sched.tick().await;
        rig.step(61_000).await;
        assert_eq!(rig.world.ops().len(), 1, "{fault}: resumed once");
        for _ in 0..3 {
            rig.world.republish(&rig.refs[0]);
            rig.step(31_000).await;
        }
        let rows = rig.rows();
        assert_eq!(rows.len(), 1, "{fault}: {rows:?}");
        assert!(rows[0].live, "{fault}: {rows:?}");
        assert_eq!(rows[0].kind, ActionKind::Retried, "{fault}: {rows:?}");
    }
}

#[tokio::test]
async fn thirty_seconds_of_silence_after_a_resume_does_not_close_the_outage() {
    let rig = rig(
        vec![session("mac-2", "s1", "claude", "working", "provider", T0)],
        BAD_GATEWAY,
    );
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.world.mute.store(true, Ordering::SeqCst);
    rig.sched.tick().await;
    rig.step(61_000).await;
    assert_eq!(rig.world.ops().len(), 1, "first probe sent");
    rig.step(31_000).await;
    rig.step(31_000).await;
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].live, "silence is not a recovery: {rows:?}");
    assert_ne!(rows[0].kind, ActionKind::Resumed);
    // Output returns: the same incident, same row, now closed.
    rig.world.mute.store(false, Ordering::SeqCst);
    rig.world.up.store(true, Ordering::SeqCst);
    for _ in 0..80 {
        if rig.rows().iter().any(|row| !row.live) {
            break;
        }
        rig.step(30_000).await;
    }
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "one incident, one row: {rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Resumed);
    assert!(!rows[0].live);
}

fn provider_working(state_since: i64) -> FleetSession {
    session("mac-2", "s1", "claude", "working", "provider", state_since)
}

/// The baseline pass, then the typed stream stays quiet for the stall threshold (5 min): the
/// pass at the threshold is the stall's first restart.
async fn quiet_until_stalled(rig: &Rig) {
    rig.sched.tick().await;
    rig.step(5 * MIN).await;
}

#[tokio::test]
async fn lease_renewals_do_not_hide_a_stall() {
    let rig = rig(vec![provider_working(T0 - 10 * MIN)], "thinking...");
    rig.sched.tick().await;
    for _ in 0..9 {
        rig.world.republish(&rig.refs[0]);
        rig.step(30_000).await;
    }
    assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
    rig.world.republish(&rig.refs[0]);
    rig.step(30_000).await;
    assert_eq!(rig.world.ops().len(), 2, "{:?}", rig.world.ops());
}

#[tokio::test]
async fn a_long_tool_call_that_still_prints_is_no_stall() {
    let rig = rig(vec![provider_working(T0 - 10 * MIN)], "running a build");
    rig.sched.tick().await;
    for _ in 0..40 {
        let now = rig.clock.0.load(Ordering::SeqCst);
        rig.fleet.0.lock().unwrap()[0].output_at_ms = Some(now);
        rig.step(30_000).await;
    }
    assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
    // The output stops too: now it is a stall.
    rig.step(5 * MIN).await;
    assert_eq!(rig.world.ops().len(), 2, "{:?}", rig.world.ops());
}

/// Claude reports no end for a turn the owner interrupts with Esc: its last report stays
/// `working` while the screen shows no running turn. An older peer says nothing of either sign.
#[tokio::test]
async fn a_quiet_session_not_known_to_run_a_turn_is_never_restarted() {
    let mut interrupted = provider_working(T0 - 10 * MIN);
    interrupted.screen_working = Some(false);
    let mut unread = provider_working(T0 - 10 * MIN);
    unread.screen_working = None;
    for quiet in [interrupted, unread] {
        let rig = rig(vec![quiet], "thinking...");
        rig.sched.tick().await;
        for _ in 0..40 {
            rig.world.republish(&rig.refs[0]);
            rig.step(30_000).await;
        }
        assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
        assert!(rig.rows().is_empty(), "{:?}", rig.rows());
        // Once the screen shows the turn, the quiet time counts from then on.
        rig.fleet.0.lock().unwrap()[0].screen_working = Some(true);
        rig.step(30_000).await;
        assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
        rig.step(5 * MIN).await;
        assert_eq!(rig.world.ops().len(), 2, "{:?}", rig.world.ops());
    }
}

#[tokio::test]
async fn a_session_whose_output_time_is_unknown_is_never_restarted() {
    let mut quiet = provider_working(T0 - 10 * MIN);
    quiet.output_at_ms = None;
    let rig = rig(vec![quiet], "thinking...");
    // Its agent never reported through a daemon that keeps the time.
    let mut streams = rig.world.streams.lock().unwrap();
    streams.get_mut(&rig.refs[0]).unwrap().reported_at_ms = None;
    drop(streams);
    rig.sched.tick().await;
    for _ in 0..40 {
        rig.step(30_000).await;
    }
    assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
}

#[tokio::test]
async fn a_stall_after_the_restart_screen_change_stays_in_one_incident_and_escalates_once() {
    let rig = rig(vec![provider_working(T0 - 10 * MIN)], "thinking...");
    quiet_until_stalled(&rig).await;
    assert_eq!(rig.world.ops().len(), 2, "one Stop and one Send");
    // The Stop and Send produced a typed event at the restart time; it then freezes again.
    for _ in 0..40 {
        rig.step(30_000).await;
    }
    assert_eq!(
        rig.world.ops().len(),
        2,
        "exactly one Stop+Send: {:?}",
        rig.world.ops()
    );
    assert_eq!(rig.opened().len(), 1, "{:?}", rig.opened());
    assert_eq!(rig.rows().len(), 1, "{:?}", rig.rows());
    assert_eq!(rig.rows()[0].kind, ActionKind::Escalated);
}

#[tokio::test]
async fn a_stall_after_confirmed_recovery_gets_a_fresh_restart() {
    let rig = rig(vec![provider_working(T0 - 10 * MIN)], "thinking...");
    quiet_until_stalled(&rig).await;
    assert_eq!(rig.world.ops().len(), 2);
    // The turn settles: the provider leaves Working (a typed event), which confirms it.
    let mut idle = provider_working(T0);
    idle.state = "idle".to_owned();
    *rig.fleet.0.lock().unwrap() = vec![idle];
    rig.world.push(&rig.refs[0], "turn settled");
    rig.step(MIN).await;
    let rows = rig.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, ActionKind::Resumed);
    assert!(!rows[0].live);
    // Much later a distinct stall: a fresh incident with a fresh restart, no card.
    rig.step(60 * MIN).await;
    *rig.fleet.0.lock().unwrap() = vec![provider_working(T0)];
    rig.world.push(&rig.refs[0], "a new turn");
    rig.step(MIN).await;
    assert_eq!(rig.world.ops().len(), 2, "a fresh turn is not a stall");
    rig.step(5 * MIN).await;
    assert_eq!(rig.world.ops().len(), 4, "{:?}", rig.world.ops());
    assert!(rig.opened().is_empty());
    let rows = rig.rows();
    assert_eq!(rows.len(), 2, "unique incident keys: {rows:?}");
    assert_ne!(rows[0].incident_key, rows[1].incident_key);
}

#[tokio::test]
async fn a_spinner_after_the_send_is_not_recovery_while_the_outage_continues() {
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.world.spinner.store(true, Ordering::SeqCst);
    rig.sched.tick().await;
    rig.step(61_000).await;
    assert_eq!(
        rig.world.ops().len(),
        1,
        "first probe only: {:?}",
        rig.world.ops()
    );
    // The spinner shows right after the send; the 502 arrives on a later pass.
    rig.step(10_000).await;
    rig.world.spinner.store(false, Ordering::SeqCst);
    rig.outbreak(BAD_GATEWAY);
    for _ in 0..3 {
        rig.step(30_000).await;
    }
    assert_eq!(
        rig.world.ops().len(),
        1,
        "no sweep while the outage continues"
    );
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].live, "{rows:?}");
    assert_ne!(rows[0].kind, ActionKind::Resumed);
    // Retried on the backoff, then recovered in the same incident.
    rig.world.up.store(true, Ordering::SeqCst);
    for _ in 0..80 {
        if rig.rows().iter().any(|row| !row.live) {
            break;
        }
        rig.step(30_000).await;
    }
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "one incident, one row: {rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Resumed);
    assert!(!rows[0].live);
}

#[tokio::test]
async fn a_confirmed_member_that_faults_again_keeps_the_incident_open_and_later_recovers() {
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.world.up.store(true, Ordering::SeqCst);
    rig.sched.tick().await;
    // s1 is the probe: confirmed after the window, which sweeps s2-s4 (still confirming).
    let s1 = SessionRef::new("mac-2", "s1");
    rig.step(61_000).await;
    assert_eq!(rig.world.sends_to(&s1), 1, "{:?}", rig.world.ops());
    rig.step(61_000).await;
    let swept = rig.world.ops().len();
    assert!(
        swept >= 4,
        "the sweep reached the other members: {:?}",
        rig.world.ops()
    );
    // The confirmed s1 faults again while s2-s4 are still confirming.
    rig.world.push(&s1, BAD_GATEWAY);
    rig.step(10_000).await;
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "same incident, same row: {rows:?}");
    assert!(rows[0].live, "{rows:?}");
    assert_ne!(rows[0].kind, ActionKind::Resumed, "{rows:?}");
    // After its hold s1 is resumed again.
    for _ in 0..40 {
        if rig.world.sends_to(&s1) >= 2 {
            break;
        }
        rig.step(30_000).await;
        assert!(rig.rows()[0].live || rig.world.sends_to(&s1) >= 2);
    }
    assert!(rig.world.sends_to(&s1) >= 2, "{:?}", rig.world.ops());
    for _ in 0..80 {
        if rig.rows().iter().any(|row| !row.live) {
            break;
        }
        rig.step(30_000).await;
    }
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "exactly one closed row: {rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Resumed);
    assert!(!rows[0].live);
}

#[tokio::test]
async fn a_freeze_after_post_restart_output_is_a_stall_in_the_same_incident() {
    let rig = rig(vec![provider_working(T0 - 10 * MIN)], "thinking...");
    quiet_until_stalled(&rig).await;
    assert_eq!(rig.world.ops().len(), 2, "one Stop and one Send");
    // A typed event 40 s after the restart, then the stream froze for good.
    rig.step(40_000).await;
    rig.world.push(&rig.refs[0], "running a tool");
    for _ in 0..40 {
        rig.step(30_000).await;
    }
    assert_eq!(
        rig.world.ops().len(),
        2,
        "exactly one Stop+Send: {:?}",
        rig.world.ops()
    );
    assert_eq!(rig.opened().len(), 1, "{:?}", rig.opened());
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Escalated);
}

#[tokio::test]
async fn restart_closes_stale_live_rows_and_never_reuses_incident_keys() {
    let first = rig(vec![provider_working(T0)], BAD_GATEWAY);
    first.sched.tick().await;
    first.outbreak(BAD_GATEWAY);
    first.sched.tick().await;
    first.step(61_000).await;
    let before = first.rows();
    assert_eq!(before.len(), 1);
    assert!(before[0].live);
    // The daemon restarts: a new scheduler over the same persisted rows.
    let again = rig_with(
        vec![provider_working(T0)],
        BAD_GATEWAY,
        first.log.clone(),
        first.clock.clone(),
    );
    again.sched.tick().await;
    again.outbreak(BAD_GATEWAY);
    again.sched.tick().await;
    again.step(61_000).await;
    let rows = again.rows();
    assert_eq!(
        rows.len(),
        2,
        "the old row is kept, the new incident has its own: {rows:?}"
    );
    assert_ne!(rows[0].incident_key, rows[1].incident_key);
    let old = rows
        .iter()
        .find(|r| r.incident_key == before[0].incident_key)
        .unwrap();
    assert!(
        !old.live,
        "an interrupted incident is not shown as handled: {old:?}"
    );
}

const LIMIT_WITHOUT_RESET: &str = "API Error: 429 Too Many Requests";

/// A pane of each agent as it is listed at its limit: Codex reports no failed turn.
fn panes_at_their_limit() -> Vec<FleetSession> {
    [("claude", "idle"), ("codex", "working"), ("mhc", "idle")]
        .into_iter()
        .map(|(agent, state)| FleetSession {
            screen_working: Some(false),
            ..session("mac-2", agent, agent, state, "provider", T0)
        })
        .collect()
}

/// A limit that names no reset is resumed although the hub restarted during the wait, and once:
/// a further restart after the resume sends nothing.
#[tokio::test]
async fn a_limit_without_a_reset_is_resumed_once_after_a_restart() {
    let first = rig(panes_at_their_limit(), "");
    first.sched.tick().await;
    first.outbreak(LIMIT_WITHOUT_RESET);
    first.step(MIN).await;
    assert_eq!(first.rows().iter().filter(|r| r.live).count(), 3);
    let restarted = |sessions| {
        rig_with(
            sessions,
            LIMIT_WITHOUT_RESET,
            first.log.clone(),
            first.clock.clone(),
        )
    };
    // The host of the panes does not answer the first restarted hub at all.
    let blind = restarted(panes_at_their_limit());
    set_stale(&blind, true);
    blind.sched.tick().await;
    assert_eq!(blind.rows().iter().filter(|r| r.live).count(), 3);

    let again = restarted(panes_at_their_limit());
    again.world.up.store(true, Ordering::SeqCst);
    again.sched.tick().await;
    assert!(again.world.ops().is_empty(), "the wait starts over");
    again.step(10 * MIN).await;
    for r in &again.refs {
        assert_eq!(again.world.sends_to(r), 1, "{r}");
    }
    again.step(2 * MIN).await;
    assert!(again.rows().iter().all(|r| !r.live), "{:?}", again.rows());

    let last = restarted(panes_at_their_limit());
    for _ in 0..15 {
        last.step(MIN).await;
    }
    assert!(last.world.ops().is_empty(), "{:?}", last.world.ops());
}

/// The first run's panes as a daemon that replaced its own lists them: the screen, no report of
/// the agent, and the failure its transcript ends in, if `line` names one.
fn after_update(first: &Rig, panes: Vec<FleetSession>, line: &str) -> Rig {
    let panes = panes
        .into_iter()
        .map(|pane| FleetSession {
            state_source: "screen".into(),
            ..pane
        })
        .collect();
    let rig = rig_with(panes, line, first.log.clone(), first.clock.clone());
    for r in &rig.refs {
        rig.world.unreadable.lock().unwrap().insert(r.clone());
        if !line.is_empty() {
            rig.world.name_fault(r, Some("turn-1"), None);
        }
    }
    rig
}

/// A run that waits with two idle panes for the fault `line` names.
async fn waiting_run(line: &str) -> Rig {
    let first = rig(two_idle_panes(), "");
    first.sched.tick().await;
    first.outbreak(line);
    first.sched.tick().await;
    assert!(first.rows().iter().any(|r| r.live));
    first
}

/// An update during the wait does not end it: each pane is resumed once, when it is due.
#[tokio::test]
async fn a_wait_goes_on_after_an_update_and_ends_in_one_resume() {
    for (line, wait) in [
        (LIMIT_WITHOUT_RESET, 10),
        ("API Error: 429. Try again in 5 minutes", 5),
        (BAD_GATEWAY, 1),
    ] {
        let first = waiting_run(line).await;
        let next = after_update(&first, two_idle_panes(), line);
        next.world.up.store(true, Ordering::SeqCst);
        next.sched.tick().await;
        next.step((wait - 1) * MIN).await;
        assert!(next.world.ops().is_empty(), "{line}: too early");
        assert!(next.rows().iter().any(|r| r.live), "{line}: still waited");
        for _ in 0..15 {
            next.step(MIN).await;
        }
        for r in &next.refs {
            assert_eq!(next.world.sends_to(r), 1, "{line}: {r}");
        }
        assert!(next.rows().iter().all(|r| !r.live), "{:?}", next.rows());
        assert!(next.opened().is_empty(), "{line}");

        let last = after_update(&first, two_idle_panes(), line);
        for _ in 0..15 {
            last.step(MIN).await;
        }
        assert!(last.world.ops().is_empty(), "{line}");
        assert!(last.opened().is_empty(), "{line}");
    }
}

/// A pane a new daemon cannot resume, as nothing says what it waits for or nothing can be sent,
/// is brought to the owner once, and no row claims it any more.
#[tokio::test]
async fn a_pane_that_cannot_be_resumed_after_an_update_is_told_once() {
    for line in ["", BAD_GATEWAY] {
        let first = waiting_run(BAD_GATEWAY).await;
        let next = after_update(&first, two_idle_panes(), line);
        next.world.fail_send.store(true, Ordering::SeqCst);
        next.sched.tick().await;
        assert!(next.opened().is_empty(), "not at first sight");
        for _ in 0..20 {
            next.step(MIN).await;
        }
        assert_eq!(next.opened().len(), 2, "{line}: one card for each pane");
        assert!(next.rows().iter().all(|r| !r.live), "{:?}", next.rows());

        let last = after_update(&first, two_idle_panes(), line);
        for _ in 0..20 {
            last.step(MIN).await;
        }
        assert!(last.opened().is_empty(), "{line}: told already");
        assert!(last.world.ops().is_empty(), "{line}");
    }
}

/// After an update nothing is typed into a pane that works or asks something, whatever failure
/// is still listed for it, and neither is claimed any longer.
#[tokio::test]
async fn an_update_never_resumes_a_pane_that_works_or_asks() {
    let first = waiting_run(BAD_GATEWAY).await;
    let mut panes = two_idle_panes();
    panes[0].state = "working".into();
    panes[0].screen_working = Some(true);
    panes[1].state = "blocked".into();
    let next = after_update(&first, panes, BAD_GATEWAY);
    next.sched.tick().await;
    let row = next.rows().remove(0);
    assert_eq!(named(&row), [next.refs[1].to_string()]);
    assert_eq!(row.session_ref.as_ref(), Some(&next.refs[1]));
    for _ in 0..15 {
        next.step(MIN).await;
    }
    assert!(next.world.ops().is_empty(), "{:?}", next.world.ops());
    assert!(next.opened().is_empty(), "the pane shows its question");
    assert!(next.rows().iter().all(|r| !r.live), "{:?}", next.rows());
}

/// Lists every pane of a running rig as a daemon that replaced its own does.
fn update_their_computer(rig: &Rig, state: &str) {
    for s in rig.fleet.0.lock().unwrap().iter_mut() {
        s.state_source = "screen".into();
        s.state = state.into();
        s.screen_working = Some(state == "working");
        let mut unreadable = rig.world.unreadable.lock().unwrap();
        unreadable.insert(s.session_ref.clone());
    }
}

/// Only the computer of the panes is updated and this hub runs on: each waiting pane is resumed
/// once all the same, and the row of its incident ends.
#[tokio::test]
async fn a_wait_goes_on_when_only_the_computer_of_the_panes_is_updated() {
    for line in [
        LIMIT_WITHOUT_RESET,
        "API Error: 429. Try again in 5 minutes",
        BAD_GATEWAY,
    ] {
        let rig = waiting_run(line).await;
        update_their_computer(&rig, "idle");
        rig.world.up.store(true, Ordering::SeqCst);
        for _ in 0..20 {
            rig.step(MIN).await;
        }
        for r in &rig.refs {
            assert_eq!(rig.world.sends_to(r), 1, "{line}: {r}");
        }
        for row in rig.rows() {
            assert!(!row.live, "{line}: {row:?}");
            assert_eq!(row.kind, ActionKind::Resumed, "{line}: {row:?}");
        }
        assert!(rig.opened().is_empty(), "{line}");
    }
}

/// An outage that outlasts the update: the resume that failed is tried again.
#[tokio::test]
async fn a_resume_that_fails_after_an_update_is_tried_again() {
    let first = waiting_run(BAD_GATEWAY).await;
    let next = after_update(&first, two_idle_panes(), BAD_GATEWAY);
    next.sched.tick().await;
    next.step(MIN).await;
    next.world.up.store(true, Ordering::SeqCst);
    for _ in 0..15 {
        next.step(MIN).await;
    }
    for r in &next.refs {
        assert_eq!(next.world.sends_to(r), 2, "{r}");
    }
    assert!(next.opened().is_empty());
    assert!(next.rows().iter().all(|r| !r.live), "{:?}", next.rows());
}

/// Nothing is typed into a pane whose agent has left it, also after a restart of the hub. Its row
/// ends without a card.
#[tokio::test]
async fn a_pane_whose_agent_left_is_never_resumed() {
    for line in [LIMIT_WITHOUT_RESET, BAD_GATEWAY] {
        for restarted in [false, true] {
            let first = waiting_run(line).await;
            let rig = if restarted {
                after_update(&first, two_idle_panes(), line)
            } else {
                first
            };
            for s in rig.fleet.0.lock().unwrap().iter_mut() {
                s.agent_released = Some(true);
            }
            for _ in 0..30 {
                rig.step(MIN).await;
            }
            assert!(rig.world.ops().is_empty(), "{line}: {:?}", rig.world.ops());
            assert!(rig.opened().is_empty(), "{line}");
            assert!(rig.rows().iter().all(|r| !r.live), "{:?}", rig.rows());
        }
    }
}

/// A pane whose agent left leaves the open outage of the others.
#[tokio::test]
async fn an_open_outage_does_not_name_a_pane_whose_agent_left() {
    let rig = waiting_run(BAD_GATEWAY).await;
    *rig.world.error.lock().unwrap() = BAD_GATEWAY.to_owned();
    rig.fleet.0.lock().unwrap()[0].agent_released = Some(true);
    for _ in 0..3 {
        rig.step(MIN).await;
    }
    let row = rig.rows().remove(0);
    assert!(row.live);
    assert_eq!(named(&row), [rig.refs[1].to_string()]);
    assert_eq!(rig.world.sends_to(&rig.refs[0]), 0);
}

fn set_released(rig: &Rig, released: bool) {
    for s in rig.fleet.0.lock().unwrap().iter_mut() {
        s.agent_released = Some(released);
        s.agent_present = Some(!released);
    }
}

/// An agent that left its pane for longer than the confirmation window and is opened again at the
/// same fault is resumed once, also when the hub restarted before or its daemon only has the
/// screen.
#[tokio::test]
async fn an_agent_opened_again_at_the_same_fault_is_resumed_once() {
    for line in [
        LIMIT_WITHOUT_RESET,
        "API Error: 429. Try again in 5 minutes",
        BAD_GATEWAY,
    ] {
        for restarted in [false, true] {
            for reports in [false, true] {
                let case = format!("{line}: restarted {restarted}, reports {reports}");
                let first = waiting_run(line).await;
                let rig = if restarted {
                    after_update(&first, two_idle_panes(), line)
                } else {
                    first
                };
                set_released(&rig, true);
                for _ in 0..3 {
                    rig.step(MIN).await;
                }
                assert!(rig.rows().iter().all(|r| !r.live), "{case}");
                if reports {
                    for s in rig.fleet.0.lock().unwrap().iter_mut() {
                        s.state_source = "provider".into();
                    }
                    rig.world.unreadable.lock().unwrap().clear();
                } else {
                    update_their_computer(&rig, "idle");
                }
                set_released(&rig, false);
                rig.world.up.store(true, Ordering::SeqCst);
                for _ in 0..20 {
                    rig.step(MIN).await;
                }
                for r in &rig.refs {
                    assert_eq!(rig.world.sends_to(r), 1, "{case}: {r}");
                }
                assert!(rig.rows().iter().all(|r| !r.live), "{case}");
                assert!(rig.opened().is_empty(), "{case}");
            }
        }
    }
}

/// Another conversation opened in the pane, which ended in an older failure, is left alone.
#[tokio::test]
async fn another_conversation_opened_in_a_waiting_pane_is_not_resumed() {
    let rig = waiting_run(LIMIT_WITHOUT_RESET).await;
    set_released(&rig, true);
    for _ in 0..3 {
        rig.step(MIN).await;
    }
    for r in &rig.refs {
        rig.world.name_fault(r, Some("older-turn"), Some(T0 - MIN));
    }
    set_released(&rig, false);
    for _ in 0..20 {
        rig.step(MIN).await;
    }
    assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
    assert!(rig.rows().iter().all(|r| !r.live), "{:?}", rig.rows());
}

/// So is one the hub finds in the pane after a restart, whether it was opened before the hub ran
/// again or while it watched, and whether it reports by itself or only shows on the screen.
#[tokio::test]
async fn another_conversation_opened_across_a_hub_restart_is_not_resumed() {
    for line in [LIMIT_WITHOUT_RESET, BAD_GATEWAY] {
        for watched in [false, true] {
            for reports in [false, true] {
                let case = format!("{line}: watched {watched}, reports {reports}");
                let first = waiting_run(line).await;
                let rig = after_update(&first, two_idle_panes(), line);
                if watched {
                    set_released(&rig, true);
                    for _ in 0..3 {
                        rig.step(MIN).await;
                    }
                    set_released(&rig, false);
                }
                for s in rig.fleet.0.lock().unwrap().iter_mut() {
                    s.conversation_id = Some("another".into());
                    if reports {
                        s.state_source = "provider".into();
                    }
                }
                if reports {
                    rig.world.unreadable.lock().unwrap().clear();
                }
                for r in &rig.refs {
                    rig.world.name_fault(r, Some("older-turn"), None);
                }
                for _ in 0..20 {
                    rig.step(MIN).await;
                }
                assert!(rig.world.ops().is_empty(), "{case}: {:?}", rig.world.ops());
                assert!(rig.opened().is_empty(), "{case}");
                assert!(rig.rows().iter().all(|r| !r.live), "{case}");
            }
        }
    }
}

/// An agent may leave its pane while its computer is updated, and nobody sees it. When a resume is
/// due and nothing shows the agent there, nothing is typed and the owner is asked once.
#[tokio::test]
async fn a_pane_whose_agent_is_not_seen_after_an_update_gets_one_card() {
    for line in [LIMIT_WITHOUT_RESET, BAD_GATEWAY] {
        for restarted in [false, true] {
            // An older computer does not say whether it sees the agent.
            for present in [Some(false), None] {
                let case = format!("{line}: restarted {restarted}, present {present:?}");
                let unseen = |rig: &Rig| {
                    for s in rig.fleet.0.lock().unwrap().iter_mut() {
                        s.agent_present = present;
                    }
                };
                let first = waiting_run(line).await;
                let rig = if restarted {
                    after_update(&first, two_idle_panes(), line)
                } else {
                    first
                };
                update_their_computer(&rig, "idle");
                unseen(&rig);
                for _ in 0..30 {
                    rig.step(MIN).await;
                }
                assert!(rig.world.ops().is_empty(), "{case}: {:?}", rig.world.ops());
                assert_eq!(rig.opened().len(), 2, "{case}: one card for each pane");
                assert!(rig.rows().iter().all(|r| !r.live), "{case}");

                let last = after_update(&rig, two_idle_panes(), line);
                unseen(&last);
                for _ in 0..30 {
                    last.step(MIN).await;
                }
                assert!(last.world.ops().is_empty(), "{case}");
                assert!(last.opened().is_empty(), "{case}: told already");
            }
        }
    }
}

/// The owner's "stop" also holds for a member whose agent had left and is opened again.
#[tokio::test]
async fn an_agent_opened_again_after_the_owner_said_stop_is_left_alone() {
    let rig = waiting_run(BAD_GATEWAY).await;
    *rig.world.error.lock().unwrap() = BAD_GATEWAY.to_owned();
    rig.fleet.0.lock().unwrap()[0].agent_released = Some(true);
    for _ in 0..60 {
        if !rig.opened().is_empty() {
            break;
        }
        rig.step(MIN).await;
    }
    let card = rig.opened().remove(0).prompt.prompt_id;
    rig.sched.answer_card(&card, 1).await.unwrap();
    set_released(&rig, false);
    rig.world.up.store(true, Ordering::SeqCst);
    for _ in 0..10 {
        rig.step(MIN).await;
    }
    assert_eq!(rig.world.sends_to(&rig.refs[0]), 0);
    assert!(rig.rows().iter().all(|r| !r.live), "{:?}", rig.rows());
}

/// "Keep retrying" gives the panes an update left without a report a fresh set of resumes.
#[tokio::test]
async fn keep_retrying_goes_on_with_panes_whose_computer_was_updated() {
    let rig = waiting_run(BAD_GATEWAY).await;
    *rig.world.error.lock().unwrap() = BAD_GATEWAY.to_owned();
    for _ in 0..60 {
        if !rig.opened().is_empty() {
            break;
        }
        rig.step(MIN).await;
    }
    let card = rig.opened().remove(0).prompt.prompt_id;
    let asked: Vec<usize> = rig.refs.iter().map(|r| rig.world.sends_to(r)).collect();
    update_their_computer(&rig, "idle");
    for _ in 0..25 {
        rig.step(MIN).await;
    }
    let before: Vec<usize> = rig.refs.iter().map(|r| rig.world.sends_to(r)).collect();
    for (asked, before) in asked.iter().zip(&before) {
        assert!(before - asked >= 3, "{asked} then {before}");
    }
    rig.sched.answer_card(&card, 0).await.unwrap();
    rig.world.up.store(true, Ordering::SeqCst);
    for _ in 0..10 {
        rig.step(MIN).await;
    }
    for (r, before) in rig.refs.iter().zip(before) {
        assert_eq!(rig.world.sends_to(r), before + 1, "{r}");
    }
    assert_eq!(rig.opened().len(), 1, "{:?}", rig.opened());
    assert!(rig.rows().iter().all(|r| !r.live), "{:?}", rig.rows());
}

/// The row of an incident whose panes were brought to the owner says so, and not that they
/// recovered.
#[tokio::test]
async fn an_incident_whose_panes_were_given_up_ends_as_asked() {
    for line in [LIMIT_WITHOUT_RESET, BAD_GATEWAY] {
        let rig = waiting_run(line).await;
        *rig.world.error.lock().unwrap() = line.to_owned();
        update_their_computer(&rig, "idle");
        for _ in 0..60 {
            rig.step(MIN).await;
        }
        assert_eq!(rig.opened().len(), 2, "{line}: one card for each pane");
        for row in rig.rows() {
            assert!(!row.live, "{line}: {row:?}");
            assert_eq!(row.kind, ActionKind::Escalated, "{line}: {row:?}");
        }
    }
}

/// A turn that was seen running after an update and then fails is resumed, although nothing
/// reports the failure: also when recovery had the pane before, and settled it as working.
#[tokio::test]
async fn a_turn_that_fails_unreported_after_an_update_is_resumed() {
    for waited in [true, false] {
        let rig = if waited {
            let first = waiting_run(BAD_GATEWAY).await;
            after_update(&first, two_idle_panes(), BAD_GATEWAY)
        } else {
            let rig = rig(two_idle_panes(), "");
            rig.sched.tick().await;
            rig
        };
        update_their_computer(&rig, "working");
        for _ in 0..3 {
            rig.step(MIN).await;
        }
        assert!(rig.rows().iter().all(|r| !r.live), "{:?}", rig.rows());
        assert!(rig.world.ops().is_empty());

        rig.outbreak(BAD_GATEWAY);
        update_their_computer(&rig, "idle");
        rig.world.up.store(true, Ordering::SeqCst);
        rig.step(1_000).await;
        assert!(rig.rows().iter().any(|r| r.live), "waited: {waited}");
        for _ in 0..10 {
            rig.step(MIN).await;
        }
        for r in &rig.refs {
            assert_eq!(rig.world.sends_to(r), 1, "waited: {waited}: {r}");
        }
        assert!(rig.rows().iter().all(|r| !r.live), "{:?}", rig.rows());
        assert!(rig.opened().is_empty(), "waited: {waited}");
    }
}

/// A resumed turn that ended well during an update needs nothing of its owner, whether this hub
/// was updated with it or not.
#[tokio::test]
async fn a_resumed_turn_that_ended_during_an_update_opens_no_card() {
    for restarted in [false, true] {
        let limit = waiting_run(LIMIT_WITHOUT_RESET).await;
        limit.world.up.store(true, Ordering::SeqCst);
        limit.step(10 * MIN).await;
        assert_eq!(limit.world.ops().len(), 2);
        let stalled = rig(vec![provider_working(T0 - 10 * MIN)], "thinking...");
        quiet_until_stalled(&stalled).await;
        assert_eq!(stalled.world.ops().len(), 2, "one stop, one resume");
        for first in [limit, stalled] {
            assert!(first.rows().iter().any(|r| r.live));
            let before = first.world.ops().len();
            let (next, sent) = if restarted {
                let mut panes = first.fleet.0.lock().unwrap().clone();
                for pane in &mut panes {
                    pane.state = "idle".into();
                    pane.screen_working = Some(false);
                }
                (after_update(&first, panes, ""), 0)
            } else {
                update_their_computer(&first, "idle");
                (first, before)
            };
            for _ in 0..20 {
                next.step(MIN).await;
            }
            assert!(next.opened().is_empty(), "restarted: {restarted}");
            assert_eq!(next.world.ops().len(), sent, "restarted: {restarted}");
            assert!(next.rows().iter().all(|r| !r.live), "{:?}", next.rows());
        }
    }
}

/// The pane an outage would try next works again while the other one shows a question: neither
/// gets anything typed. The other one is resumed once its question is gone.
#[tokio::test]
async fn a_working_probe_is_not_resumed_while_another_pane_asks() {
    let rig = waiting_run(BAD_GATEWAY).await;
    let (s1, s2) = (rig.refs[0].clone(), rig.refs[1].clone());
    rig.world.push(&s1, "carrying on with the task");
    let asking = ferryx_hub_engine::supervisor::panel_contract::PendingPrompt {
        custom_option_index: None,
        origin: ferryx_hub_engine::supervisor::panel_contract::PromptOrigin::Screen,
        replace_key: None,
        blocking: false,
        secret_meta: None,
        prompt_id: "p-ask".to_owned(),
        kind: "permission".to_owned(),
        question: "Do you want to proceed?".to_owned(),
        command: None,
        options: vec!["Yes".to_owned(), "No".to_owned()],
        screen_revision: Some("rev-1".to_owned()),
    };
    rig.fleet.0.lock().unwrap()[1].pending_prompt = Some(asking);
    rig.world.up.store(true, Ordering::SeqCst);
    for _ in 0..5 {
        rig.step(MIN).await;
    }
    assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
    rig.fleet.0.lock().unwrap()[1].pending_prompt = None;
    for _ in 0..15 {
        rig.step(MIN).await;
    }
    assert_eq!(rig.world.sends_to(&s1), 0);
    assert_eq!(rig.world.sends_to(&s2), 1);
}

/// A limit met while no hub ran is taken up for the pane of an open lane, unless an earlier run
/// closed an incident of the session after the fault, as when the owner said to leave it.
#[tokio::test]
async fn a_limit_met_while_no_hub_ran_is_taken_up_for_an_open_lane() {
    for settled in [false, true] {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        ferryx_hub_engine::lanes::state::insert_lane(
            &pool, "ledger", "Ledger", "lead", "/tmp", "done",
        )
        .await
        .unwrap();
        ferryx_hub_engine::lanes::state::transition(
            &pool,
            "ledger",
            ferryx_hub_engine::lanes::state::LaneStatus::Working,
            Some("started"),
        )
        .await
        .unwrap();
        ferryx_hub_engine::lanes::state::set_pane(&pool, "ledger", "w1")
            .await
            .unwrap();
        let rig = rig(
            vec![
                session("local", "w1", "claude", "idle", "provider", T0),
                session("local", "w2", "claude", "idle", "provider", T0),
            ],
            LIMIT_WITHOUT_RESET,
        );
        if settled {
            rig.log.rows.lock().unwrap().push(ActionEntry {
                id: 1,
                incident_key: "recovery:quota:local:w1:g0".into(),
                session_ref: Some(rig.refs[0].clone()),
                kind: ActionKind::Finished,
                summary: "Left it alone".into(),
                basis: String::new(),
                evidence: vec![EvidenceRef {
                    kind: "session".into(),
                    id: rig.refs[0].to_string(),
                }],
                undo: None,
                live: false,
                created_at_ms: T0,
                updated_at_ms: T0,
            });
        }
        let scheduler = RecoveryScheduler::new(RecoveryDeps {
            fleet: rig.fleet.clone(),
            control: rig.world.clone(),
            rules: rig.rules.clone(),
            log: rig.log.clone(),
            classifier: Arc::new(SessionHealthClassifier),
            clock: rig.clock.clone(),
            pause: Arc::new(PersistedPause {
                pool: pool.clone(),
                alerts: Mutex::new(HashSet::new()),
            }),
            escalations: rig.cards.clone(),
        });
        rig.world.up.store(true, Ordering::SeqCst);
        scheduler.tick().await;
        rig.clock.0.fetch_add(10 * MIN, Ordering::SeqCst);
        scheduler.tick().await;
        let sent = usize::from(!settled);
        assert_eq!(rig.world.sends_to(&rig.refs[0]), sent, "{settled}");
        assert_eq!(rig.world.sends_to(&rig.refs[1]), 0, "no lane has it");
    }
}

/// A resume that can never be sent after a limit reaches the owner, once.
#[tokio::test]
async fn a_limit_whose_resume_cannot_be_sent_asks_the_owner_once() {
    let rig = rig(
        vec![session("mac-2", "s1", "claude", "idle", "provider", T0)],
        "",
    );
    rig.sched.tick().await;
    rig.outbreak(LIMIT_WITHOUT_RESET);
    rig.world.fail_send.store(true, Ordering::SeqCst);
    rig.sched.tick().await;
    for _ in 0..2 {
        rig.step(10 * MIN).await;
    }
    assert!(rig.opened().is_empty());
    for _ in 0..4 {
        rig.step(10 * MIN).await;
    }
    assert_eq!(rig.opened().len(), 1);
}

/// While an outage lasts for one session, its row names only the sessions still in it.
#[tokio::test]
async fn an_open_outage_does_not_name_a_session_that_works_again() {
    let rig = rig(four_claude_sessions(), "");
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    assert_eq!(rig.rows()[0].evidence.len(), 4);
    // The probe works again, and nothing can be sent to the others.
    rig.world.up.store(true, Ordering::SeqCst);
    rig.step(MIN).await;
    let sent: Vec<SessionRef> = rig
        .refs
        .iter()
        .filter(|r| rig.world.sends_to(r) == 1)
        .cloned()
        .collect();
    assert_eq!(sent.len(), 1, "one probe");
    rig.world.fail_send.store(true, Ordering::SeqCst);
    rig.step(MIN).await;
    let rows = rig.rows();
    assert!(rows[0].live);
    assert_eq!(rows[0].evidence.len(), 3);
    assert!(rows[0].evidence.iter().all(|e| e.id != sent[0].as_str()));
}

/// Two idle panes of one computer, as after a turn that ended in an error.
fn two_idle_panes() -> Vec<FleetSession> {
    ["s1", "s2"]
        .into_iter()
        .map(|id| FleetSession {
            conversation_id: Some(format!("conversation-{id}")),
            ..session("mac-2", id, "claude", "idle", "provider", T0)
        })
        .collect()
}

fn named(row: &ActionEntry) -> Vec<String> {
    let sessions = row.evidence.iter().filter(|e| e.kind == "session");
    sessions.map(|e| e.id.clone()).collect()
}

/// A pane that works again without a resume from recovery leaves the open outage at once, also
/// when the incident was opened for it. It is a member again when it fails again, and the
/// owner's "stop" does not reach it while it works.
#[tokio::test]
async fn a_pane_continued_by_the_owner_leaves_an_open_outage_at_once() {
    let rig = rig(two_idle_panes(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    let (s1, s2) = (rig.refs[0].clone(), rig.refs[1].clone());
    assert_eq!(named(&rig.rows()[0]), [s1.to_string(), s2.to_string()]);
    assert_eq!(rig.rows()[0].session_ref.as_ref(), Some(&s1));

    rig.world.push(&s1, "carrying on with the task");
    rig.step(1_000).await;
    let row = rig.rows().remove(0);
    assert!(row.live);
    assert_eq!(named(&row), [s2.to_string()]);
    assert_eq!(row.session_ref.as_ref(), Some(&s2));

    // It stays out while it asks a question.
    rig.world.unreadable.lock().unwrap().insert(s1.clone());
    rig.step(1_000).await;
    assert_eq!(named(&rig.rows()[0]), [s2.to_string()]);
    rig.world.unreadable.lock().unwrap().clear();

    rig.world.push(&s1, BAD_GATEWAY);
    rig.step(1_000).await;
    assert_eq!(rig.rows().len(), 1);
    assert_eq!(named(&rig.rows()[0]), [s1.to_string(), s2.to_string()]);

    rig.world.push(&s1, "carrying on with the task");
    for _ in 0..120 {
        if !rig.opened().is_empty() {
            break;
        }
        rig.step(30_000).await;
    }
    let card = rig.opened().remove(0);
    rig.sched
        .answer_card(&card.prompt.prompt_id, 1)
        .await
        .unwrap();
    let ops = rig.world.ops();
    let stops: Vec<&String> = ops.iter().filter(|op| op.starts_with("stop ")).collect();
    assert_eq!(stops, [&format!("stop {s2}")]);
}

/// A pane that cannot be resumed, because nothing can be sent to it or its provider stays down,
/// keeps no other pane of the outage waiting.
#[tokio::test]
async fn a_probe_that_always_fails_does_not_block_the_other_panes() {
    for sendable in [false, true] {
        let rig = rig(two_idle_panes(), BAD_GATEWAY);
        rig.sched.tick().await;
        rig.outbreak(BAD_GATEWAY);
        rig.sched.tick().await;
        let (s1, s2) = (rig.refs[0].clone(), rig.refs[1].clone());
        let failing = if sendable {
            &rig.world.down
        } else {
            &rig.world.refuses
        };
        failing.lock().unwrap().insert(s1.clone());
        rig.world.up.store(true, Ordering::SeqCst);
        rig.step(MIN).await;
        assert_eq!(rig.world.sends_to(&s1), usize::from(sendable));
        assert_eq!(rig.world.sends_to(&s2), 0, "one probe at a time");
        rig.step(1_000).await;
        rig.step(2 * MIN).await;
        assert_eq!(rig.world.sends_to(&s2), 1, "sendable: {sendable}");
        rig.step(MIN).await;
        let row = rig.rows().remove(0);
        assert!(row.live, "sendable: {sendable}");
        assert_eq!(named(&row), [s1.to_string()], "sendable: {sendable}");
    }
}

/// A legacy goal lane an earlier version deferred until the supervisor's usage limit reset is
/// never retried now (the legacy goal loop is gone): its live row is closed on restore, once,
/// and nothing is sent.
#[tokio::test]
async fn a_live_legacy_goal_quota_row_is_closed_on_restore_and_never_retried() {
    let log = Arc::new(Log::default());
    log.rows.lock().unwrap().push(ActionEntry {
        id: 0,
        incident_key: format!("{GOAL_QUOTA_PREFIX}lane-9"),
        session_ref: None,
        kind: ActionKind::Retried,
        summary: "Waiting for the supervisor's usage limit to reset (goal lane-9)".to_owned(),
        basis: "quotaResume rule: resume at the reset time, else after the fallback".to_owned(),
        evidence: Vec::new(),
        undo: None,
        live: true,
        created_at_ms: T0 - MIN,
        updated_at_ms: T0 - MIN,
    });
    let rig = rig_with(Vec::new(), "", log, Arc::new(FakeClock(AtomicI64::new(T0))));
    rig.step(10 * MIN).await;
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!rows[0].live, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Finished);
    assert!(
        rows[0].summary.contains("legacy goal loop is gone"),
        "{rows:?}"
    );
    let writes = *rig.log.writes.lock().unwrap();
    rig.step(10 * MIN).await;
    assert_eq!(*rig.log.writes.lock().unwrap(), writes, "closed once");
    assert!(rig.world.ops().is_empty());
}

#[tokio::test]
async fn a_vanished_session_is_never_reported_as_resumed() {
    let rig = rig(vec![provider_working(T0)], BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    rig.step(61_000).await;
    assert_eq!(rig.world.ops().len(), 1);
    rig.fleet.0.lock().unwrap().clear();
    for _ in 0..6 {
        rig.step(30_000).await;
    }
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!rows[0].live, "{rows:?}");
    assert_ne!(rows[0].kind, ActionKind::Resumed, "{rows:?}");
}

#[tokio::test]
async fn recovery_and_wakes_never_continue_a_held_lane() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let goal = ferryx_hub_work::testkit::admit(&pool, "held-lane")
        .await
        .unwrap()
        .goal_id;
    ferryx_hub_work::testkit::show(&pool, &goal, "running")
        .await
        .unwrap();
    let key: String = sqlx::query_scalar("SELECT lane_key FROM supervisor_goals WHERE goal_id = ?")
        .bind(&goal)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE lanes SET lead_session_key = 'lead-a' WHERE key = ?")
        .bind(&key)
        .execute(&pool)
        .await
        .unwrap();
    ferryx_hub_engine::lanes::pause::pause(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        &key,
        "owner",
    )
    .await
    .unwrap();
    ferryx_hub_engine::lanes::threads::remember_thread_ref(
        &pool,
        &key,
        "slack:C123:1700000000.000001",
    )
    .await
    .unwrap();

    let gate = Arc::new(PersistedPause {
        pool: pool.clone(),
        alerts: Mutex::new(HashSet::new()),
    });
    let rig = rig(
        vec![session(
            "local", "lead-a", "claude", "working", "screen", T0,
        )],
        "",
    );
    let scheduler = Arc::new(RecoveryScheduler::new(RecoveryDeps {
        fleet: rig.fleet.clone(),
        control: rig.world.clone(),
        rules: rig.rules.clone(),
        log: rig.log.clone(),
        classifier: Arc::new(SessionHealthClassifier),
        clock: rig.clock.clone(),
        pause: gate.clone(),
        escalations: rig.cards.clone(),
    }));
    rig.clock.0.fetch_add(2 * MIN, Ordering::SeqCst);
    scheduler.tick().await;
    assert!(
        ferryx_hub_engine::lanes::pause::is_paused(&pool, &key)
            .await
            .unwrap()
    );
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(&key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "blocked");

    let wake = ferryx_hub_engine::supervisor::wakes::WakeScheduler::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        Arc::new(NoopWake),
    );
    wake.tick(chrono::Utc::now()).await.unwrap();
    assert!(
        ferryx_hub_engine::lanes::pause::is_paused(&pool, &key)
            .await
            .unwrap()
    );

    let worker = FleetSession {
        state: "working".into(),
        ..rig.fleet.0.lock().unwrap()[0].clone()
    };
    assert_eq!(
        gate.alerts.lock().unwrap().len(),
        1,
        "tick observed the active stretch once"
    );
    let alerts = || async {
        sqlx::query_as::<_, (String, Option<String>, String, String)>(
            "SELECT kind, lane_key, lead_session_key, body FROM lane_events WHERE kind = 'held_lane_active' ORDER BY id",
        ).fetch_all(&pool).await.unwrap()
    };
    let first = alerts().await;
    assert_eq!(
        first.len(),
        1,
        "the lead is told once when a held lane starts working: {first:?}"
    );
    assert_eq!(first[0].1.as_deref(), Some(key.as_str()));
    assert_eq!(first[0].2, "lead-a");
    assert!(
        first[0].3.contains(&key) && first[0].3.contains("local:lead-a"),
        "{}",
        first[0].3
    );
    assert!(
        !gate.observe_held(&worker).await,
        "one active working stretch alerts once"
    );
    scheduler.tick().await;
    assert_eq!(
        alerts().await.len(),
        1,
        "a second pass in the same stretch is not a second notice"
    );
    let stopped = FleetSession {
        state: "idle".into(),
        ..worker.clone()
    };
    assert!(!gate.observe_held(&stopped).await);
    assert!(
        gate.observe_held(&worker).await,
        "a new active stretch alerts once again"
    );
    assert_eq!(
        alerts().await.len(),
        2,
        "the idle gap ended the stretch: the lead hears the next one"
    );
    assert_eq!(gate.alerts.lock().unwrap().len(), 1);
    // Explicit continue releases the lane and clears its stretch, so a lane held again is news.
    assert_eq!(
        ferryx_hub_engine::supervisor::hold::resume_slack_thread(
            &pool,
            &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            "C123",
            "1700000000.000001"
        )
        .await
        .unwrap(),
        vec![key.clone()]
    );
    assert!(ferryx_hub_engine::lanes::pause::pause(
        &pool,
        &ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        &key,
        "owner"
    )
    .await
    .unwrap());
    assert!(
        gate.observe_held(&worker).await,
        "a re-held lane alerts on its next active stretch"
    );
    assert_eq!(
        alerts().await.len(),
        3,
        "one notice per active stretch, never per pass"
    );
    assert!(
        ferryx_hub_engine::lanes::pause::is_paused(&pool, &key)
            .await
            .unwrap()
    );
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(&key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "blocked");
}

#[tokio::test]
async fn members_that_recover_on_their_own_are_not_reported_as_ended() {
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    // Before the first backoff elapses the errors scroll away: every session shows healthy
    // output only and stays in the fleet.
    for r in rig.refs.clone() {
        rig.world.push(&r, "carrying on with the task");
    }
    rig.step(30_000).await;
    rig.step(30_000).await;
    assert!(
        rig.world.ops().is_empty(),
        "nothing was sent: {:?}",
        rig.world.ops()
    );
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!rows[0].live, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Finished);
    assert!(rows[0].summary.contains("on their own"), "{rows:?}");
    assert!(!rows[0].summary.contains("ended"), "{rows:?}");
}

#[tokio::test]
async fn an_ordinary_prompt_after_the_probe_send_is_progress_and_sweeps_the_rest() {
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    rig.step(61_000).await;
    let s1 = SessionRef::new("mac-2", "s1");
    assert_eq!(
        rig.world.sends_to(&s1),
        1,
        "probe sent: {:?}",
        rig.world.ops()
    );
    // The probe resumed and now asks an ordinary permission question.
    rig.world.push(&s1, "Do you want to proceed? 1. Yes 2. No");
    {
        let mut fleet = rig.fleet.0.lock().unwrap();
        let s = fleet.iter_mut().find(|s| s.session_ref == s1).unwrap();
        s.pending_prompt = Some(
            ferryx_hub_engine::supervisor::panel_contract::PendingPrompt {
                custom_option_index: None,
                origin: ferryx_hub_engine::supervisor::panel_contract::PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
                prompt_id: "p-ask".to_owned(),
                kind: "permission".to_owned(),
                question: "Do you want to proceed?".to_owned(),
                command: None,
                options: vec!["Yes".to_owned(), "No".to_owned()],
                screen_revision: Some("rev-1".to_owned()),
            },
        );
    }
    rig.world.up.store(true, Ordering::SeqCst);
    for _ in 0..4 {
        rig.step(30_000).await;
    }
    for n in 2..=4 {
        let r = SessionRef::new("mac-2", &format!("s{n}"));
        assert!(
            rig.world.sends_to(&r) >= 1,
            "{r} was swept: {:?}",
            rig.world.ops()
        );
    }
    assert!(rig.opened().is_empty(), "no false unreachable card");
    for _ in 0..8 {
        if rig.rows().iter().any(|row| !row.live) {
            break;
        }
        rig.step(30_000).await;
    }
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!rows[0].live, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Resumed);
}

#[tokio::test]
async fn a_restarted_stall_that_asks_a_prompt_closes_instead_of_escalating() {
    let rig = rig(vec![provider_working(T0 - 10 * MIN)], "thinking...");
    quiet_until_stalled(&rig).await;
    assert_eq!(rig.world.ops().len(), 2);
    let mut asking = provider_working(T0 - 10 * MIN);
    asking.pending_prompt = Some(
        ferryx_hub_engine::supervisor::panel_contract::PendingPrompt {
            custom_option_index: None,
            origin: ferryx_hub_engine::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p-ask".to_owned(),
            kind: "permission".to_owned(),
            question: "Run the tests?".to_owned(),
            command: None,
            options: vec!["Yes".to_owned(), "No".to_owned()],
            screen_revision: Some("rev-1".to_owned()),
        },
    );
    *rig.fleet.0.lock().unwrap() = vec![asking];
    for _ in 0..30 {
        rig.step(30_000).await;
    }
    assert!(rig.opened().is_empty(), "{:?}", rig.opened());
    assert_eq!(rig.world.ops().len(), 2, "no second restart");
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Resumed);
}

#[tokio::test]
async fn recovery_card_answers_do_what_they_say() {
    // Stall: "keep going" gives a fresh restart, "leave it" closes and stays away.
    let rig = rig(vec![provider_working(T0 - 10 * MIN)], "thinking...");
    quiet_until_stalled(&rig).await;
    for _ in 0..20 {
        rig.step(30_000).await;
    }
    let card = rig.opened().remove(0);
    let id = card.prompt.prompt_id.clone();
    assert_eq!(
        rig.sched.answer_card(&id, 7).await,
        Err(CardError::BadOption)
    );
    assert_eq!(
        rig.sched.answer_card("recovery:nope:g0", 0).await,
        Err(CardError::NotOpen)
    );
    assert_eq!(
        rig.sched.answer_card("not-recovery", 0).await,
        Err(CardError::NotOpen)
    );
    rig.sched.answer_card(&id, 0).await.unwrap();
    assert_eq!(rig.cards.resolved.lock().unwrap().len(), 1);
    rig.step(30_000).await;
    assert_eq!(
        rig.world.ops().len(),
        4,
        "one more Stop+Send: {:?}",
        rig.world.ops()
    );
    for _ in 0..30 {
        rig.step(30_000).await;
    }
    let second = rig.opened().pop().unwrap();
    assert_eq!(rig.opened().len(), 2);
    let ops = rig.world.ops().len();
    rig.sched
        .answer_card(&second.prompt.prompt_id, 1)
        .await
        .unwrap();
    for _ in 0..30 {
        rig.step(30_000).await;
    }
    assert_eq!(rig.world.ops().len(), ops, "left alone after 'leave it'");
    assert_eq!(
        rig.sched.answer_card(&second.prompt.prompt_id, 1).await,
        Err(CardError::NotOpen)
    );
}

#[tokio::test]
async fn the_stop_answer_interrupts_each_session_once_and_leaves_them_alone() {
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    for _ in 0..120 {
        if !rig.opened().is_empty() {
            break;
        }
        rig.step(30_000).await;
    }
    let card = rig.opened().remove(0);
    let before = rig.world.ops().len();
    rig.sched
        .answer_card(&card.prompt.prompt_id, 1)
        .await
        .unwrap();
    let ops = rig.world.ops();
    assert_eq!(
        ops[before..]
            .iter()
            .filter(|op| op.starts_with("stop "))
            .count(),
        4,
        "{ops:?}"
    );
    assert_eq!(
        rig.sched.answer_card(&card.prompt.prompt_id, 1).await,
        Err(CardError::NotOpen)
    );
    // The interrupted agents report idle (a typed state change), so no stall follows either.
    for s in rig.fleet.0.lock().unwrap().iter_mut() {
        s.state = "idle".into();
    }
    // Opening or resizing a stopped pane publishes it again, its last error unchanged.
    for _ in 0..10 {
        for r in &rig.refs {
            rig.world.republish(r);
        }
        rig.step(30_000).await;
    }
    assert_eq!(
        rig.world.ops().len(),
        ops.len(),
        "no Ctrl-C repeated, nothing resent"
    );
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Stopped);
    assert!(!rows[0].live);
}

/// Steps a refused session through both confirmation windows: the card opens after one, the
/// Escalated row follows once the card has been visible for another.
async fn refuse_visibly(rig: &Rig) {
    rig.step(30_000).await;
    assert!(
        rig.opened().is_empty(),
        "no card inside the confirmation window"
    );
    rig.step(30_000).await;
    assert_eq!(rig.opened().len(), 1, "card after the window");
    assert!(
        rig.rows().is_empty(),
        "no row before the card was visible for a window"
    );
    rig.step(60_000).await;
    assert_eq!(rig.rows().len(), 1, "{:?}", rig.rows());
    assert_eq!(rig.rows()[0].kind, ActionKind::Escalated);
}

#[tokio::test]
async fn a_refused_row_and_card_are_cleared_when_the_session_moves_on() {
    let rig = rig(
        vec![session("mac-2", "s1", "aider", "working", "provider", T0)],
        BAD_GATEWAY,
    );
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    refuse_visibly(&rig).await;
    assert!(rig.rows()[0].live);
    rig.outbreak("all good, carrying on with the task");
    rig.step(30_000).await;
    assert_eq!(
        rig.cards.resolved.lock().unwrap().len(),
        1,
        "card withdrawn"
    );
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!rows[0].live, "{rows:?}");
    // Fresh trouble is a new incident with its own key and card.
    rig.outbreak(BAD_GATEWAY);
    rig.step(30_000).await;
    for _ in 0..4 {
        rig.step(30_000).await;
    }
    assert_eq!(rig.opened().len(), 2);
    assert_eq!(rig.rows().len(), 2);
    assert_ne!(rig.rows()[0].incident_key, rig.rows()[1].incident_key);
}

#[tokio::test]
async fn a_refused_row_and_card_are_cleared_when_the_session_ends() {
    let rig = rig(
        vec![session("mac-2", "s1", "aider", "working", "provider", T0)],
        BAD_GATEWAY,
    );
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    refuse_visibly(&rig).await;
    rig.fleet.0.lock().unwrap().clear();
    for _ in 0..4 {
        rig.step(30_000).await;
    }
    assert_eq!(rig.cards.resolved.lock().unwrap().len(), 1);
    assert_eq!(rig.rows().len(), 1);
    assert!(!rig.rows()[0].live);
}

#[tokio::test]
async fn a_transient_refusal_opens_no_card_and_writes_no_row() {
    // GAP-S10: an unknown-agent fault that clears inside the confirmation window is no
    // action of the supervisor's, so the action log and the owner never see it.
    let rig = rig(
        vec![session("mac-2", "s1", "aider", "working", "provider", T0)],
        BAD_GATEWAY,
    );
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    rig.step(30_000).await;
    rig.outbreak("all good, carrying on with the task");
    rig.step(20_000).await;
    for _ in 0..10 {
        rig.step(30_000).await;
    }
    assert!(rig.opened().is_empty(), "{:?}", rig.opened());
    assert!(rig.rows().is_empty(), "{:?}", rig.rows());
    assert_eq!(*rig.log.writes.lock().unwrap(), 0);
    assert!(rig.world.ops().is_empty());
    // Same for a session that ends inside the window.
    rig.outbreak(BAD_GATEWAY);
    rig.step(30_000).await;
    rig.fleet.0.lock().unwrap().clear();
    for _ in 0..6 {
        rig.step(30_000).await;
    }
    assert!(rig.opened().is_empty(), "{:?}", rig.opened());
    assert!(rig.rows().is_empty(), "{:?}", rig.rows());
}

#[tokio::test]
async fn a_card_withdrawn_before_its_row_writes_no_row() {
    let rig = rig(
        vec![session("mac-2", "s1", "aider", "working", "provider", T0)],
        BAD_GATEWAY,
    );
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    rig.step(60_000).await;
    assert_eq!(rig.opened().len(), 1);
    rig.outbreak("all good, carrying on with the task");
    rig.step(30_000).await;
    assert_eq!(
        rig.cards.resolved.lock().unwrap().len(),
        1,
        "card withdrawn"
    );
    for _ in 0..6 {
        rig.step(30_000).await;
    }
    assert!(rig.rows().is_empty(), "{:?}", rig.rows());
}

#[tokio::test]
async fn an_incident_with_a_retry_keeps_one_row_edited_in_place() {
    let rig = rig(
        vec![session("mac-2", "s1", "claude", "working", "provider", T0)],
        BAD_GATEWAY,
    );
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    rig.world.up.store(true, Ordering::SeqCst);
    for _ in 0..6 {
        rig.step(30_000).await;
    }
    assert_eq!(rig.world.sends_to(&SessionRef::new("mac-2", "s1")), 1);
    assert!(*rig.log.writes.lock().unwrap() >= 2, "written, then edited");
    let rows = rig.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, ActionKind::Resumed);
    assert!(!rows[0].live);
}

#[tokio::test]
async fn a_transient_observation_loss_does_not_resend_the_resume() {
    let rig = rig(vec![provider_working(T0)], BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.world.up.store(true, Ordering::SeqCst);
    rig.sched.tick().await;
    rig.step(61_000).await;
    let s1 = SessionRef::new("mac-2", "s1");
    assert_eq!(rig.world.sends_to(&s1), 1);
    // The fleet listing drops the session for one pass, then it is back.
    let kept = rig.fleet.0.lock().unwrap().clone();
    rig.fleet.0.lock().unwrap().clear();
    rig.step(20_000).await;
    *rig.fleet.0.lock().unwrap() = kept;
    // Then its terminal is unreadable for a pass.
    rig.world.unreadable.lock().unwrap().insert(s1.clone());
    rig.step(20_000).await;
    rig.world.unreadable.lock().unwrap().clear();
    for _ in 0..6 {
        rig.step(10_000).await;
    }
    assert_eq!(rig.world.sends_to(&s1), 1, "{:?}", rig.world.ops());
}

#[tokio::test]
async fn a_failed_send_after_stop_never_repeats_ctrl_c() {
    let rig = rig(vec![provider_working(T0 - 10 * MIN)], "thinking...");
    rig.world.fail_send.store(true, Ordering::SeqCst);
    quiet_until_stalled(&rig).await;
    assert_eq!(rig.world.ops(), vec!["stop mac-2:s1".to_owned()]);
    for _ in 0..3 {
        rig.step(30_000).await;
    }
    assert_eq!(rig.world.ops().len(), 1, "backing off, nothing repeated");
    rig.world.fail_send.store(false, Ordering::SeqCst);
    rig.step(2 * MIN).await;
    assert_eq!(
        rig.world.ops(),
        vec![
            "stop mac-2:s1".to_owned(),
            "send mac-2:s1 continue".to_owned()
        ],
        "one Ctrl-C, then only the text"
    );
}

#[tokio::test]
async fn budgets_and_resume_text_come_from_the_rules() {
    let rig = rig(four_claude_sessions(), BAD_GATEWAY);
    rig.set_rule(
        RuleKind::UpstreamRetry,
        serde_json::json!({ "budgetSecs": 120, "resumeText": "go on" }),
    );
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.sched.tick().await;
    for _ in 0..12 {
        rig.step(30_000).await;
    }
    let opened = rig.opened();
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert!(
        opened[0].prompt.question.contains("2 minutes"),
        "{:?}",
        opened[0].prompt.question
    );
    assert!(
        rig.world.ops().iter().any(|op| op.ends_with(" go on")),
        "{:?}",
        rig.world.ops()
    );
    assert!(rig.world.ops().iter().all(|op| !op.ends_with(" continue")));
}

#[tokio::test]
async fn screen_text_alone_never_stops_types_or_opens_an_incident() {
    // A screen-sourced session (no typed provenance) whose pane shows a 502 and a 429: the
    // fault is visible only as screen text, so recovery is observe-only for it.
    let mut blind = session("mac-2", "s1", "claude", "working", "screen", T0);
    blind.last_assistant_line = Some("API Error: 429 rate limit".to_owned());
    blind.reason = Some(BAD_GATEWAY.to_owned());
    let rig = rig(vec![blind], BAD_GATEWAY);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    rig.outbreak("API Error: 429 Too Many Requests. Try again in 1 minutes");
    for _ in 0..80 {
        rig.step(30_000).await;
    }
    assert!(
        rig.world.ops().is_empty(),
        "nothing stopped or typed: {:?}",
        rig.world.ops()
    );
    assert!(rig.rows().is_empty(), "{:?}", rig.rows());
    assert!(rig.opened().is_empty());
}

#[tokio::test]
async fn an_observe_only_session_never_gets_a_stall_restart() {
    // Provider-reported working for an hour, but no typed event sequence: no stall verdict.
    let rig = rig(vec![provider_working(T0 - 60 * MIN)], "thinking...");
    rig.world
        .unreadable
        .lock()
        .unwrap()
        .insert(rig.refs[0].clone());
    for _ in 0..40 {
        rig.step(30_000).await;
    }
    assert!(rig.world.ops().is_empty(), "{:?}", rig.world.ops());
    assert!(rig.rows().is_empty());
}

/// Every agent the supervisor recovers, on this computer and on a paired one.
fn supported_sessions(state: &str) -> Vec<FleetSession> {
    ["claude", "codex", "mhc", "omp"]
        .into_iter()
        .flat_map(|agent| {
            ["this-mac", "paired-linux"]
                .into_iter()
                .map(move |host| session(host, agent, agent, state, "provider", T0))
        })
        .collect()
}

#[tokio::test]
async fn every_supported_agent_resumes_after_an_upstream_error_on_every_computer() {
    let rig = rig(supported_sessions("idle"), BAD_GATEWAY);
    rig.world.up.store(true, Ordering::SeqCst);
    rig.sched.tick().await;
    rig.outbreak(BAD_GATEWAY);
    for _ in 0..20 {
        rig.step(30_000).await;
    }
    for r in &rig.refs {
        assert_eq!(rig.world.sends_to(r), 1, "{r}: {:?}", rig.world.ops());
    }
    assert!(rig.opened().is_empty(), "{:?}", rig.opened());
}

#[tokio::test]
async fn every_supported_agent_resumes_at_its_quota_reset_on_every_computer() {
    const LIMIT: &str = "Usage limit reached. Try again in 3 minutes";
    let rig = rig(supported_sessions("idle"), LIMIT);
    rig.world.up.store(true, Ordering::SeqCst);
    rig.sched.tick().await;
    rig.outbreak(LIMIT);
    rig.sched.tick().await;
    rig.step(2 * MIN).await;
    assert!(rig.world.ops().is_empty(), "still before the reset");
    for _ in 0..6 {
        rig.step(31_000).await;
    }
    for r in &rig.refs {
        assert_eq!(rig.world.sends_to(r), 1, "{r}: {:?}", rig.world.ops());
    }
}

#[tokio::test]
async fn every_supported_agent_is_restarted_once_when_it_stalls_on_every_computer() {
    let rig = rig(supported_sessions("working"), "thinking...");
    rig.world.up.store(true, Ordering::SeqCst);
    quiet_until_stalled(&rig).await;
    for r in &rig.refs {
        let stop = format!("stop {r}");
        assert_eq!(rig.world.ops().iter().filter(|op| **op == stop).count(), 1);
        assert_eq!(rig.world.sends_to(r), 1, "{r}: {:?}", rig.world.ops());
    }
}
