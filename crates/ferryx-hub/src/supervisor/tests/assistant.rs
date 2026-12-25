//! The project assistant end to end (supervisor-project-assistant todo 11): scenarios S1-S10
//! over the real store, digest, wake loop, record directives, speak policy, owner closes and
//! brief windows, on the scripted engine with a fake fleet, a fixed PR lane and injected time.
//! Times are 2026-12-15 UTC; the owner is in Seoul (the test default), so 01:00Z is 10:00 local,
//! inside active hours, and the extra brief windows are 04:00Z (13:00) and 08:00Z (17:00).
use std::future::Future;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::agent_control::RecordingControl;
use crate::chat::owner_turn::{Conversation, Engine};
use crate::chat::telegram::{parse_update, Telegram};
use crate::error::{HubError, Result as HubResult};
use crate::meta::mhc_supervisor::tests::{all_capabilities, Harness, Script};
use crate::meta::mhc_supervisor::MhcSupervisor;
use crate::supervisor::session_tools::{FleetSource, SessionTools};
use crate::secretary::watch::tests::FakeProbe;
use crate::secretary::{runner, BriefTarget, Deps, Settings};
use crate::supervisor::app_work::SUPERVISOR_TOOL_NOT_ALLOWED;
use crate::supervisor::assistant::{
    self, AssistantBrief, AssistantLoop, AssistantWorkTools, Outcome, BRIEF_TAG, WAKE_TAG,
};
use crate::supervisor::panel_contract::{FleetSession, SessionControl, SessionRef};
use crate::supervisor::pr_lane::{CheckState, PrLane, PrLaneKind, PullRequest};
use crate::supervisor::project_record::{self, Kind, BLOCK_HEADER, PICTURE_HEADER};
use crate::supervisor::system_work::tests::owner_pool;
use crate::supervisor::{settings, SupervisorRuntime};

/// The owner home the supervisor is enabled for.
const HOME: &str = "/home/owner/.omo";
/// The ferryx checkout `owner_pool` binds on host-a.
const CHECKOUT: &str = "/home/owner/code/ferryx";
const REPO: &str = "example/ferryx";
/// The blocker a wake reports when session s1 waits for input.
const BLOCKER: &str = "[blocker] session:host-a/s1 입력 대기 중";

fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 15, hour, minute, 0).unwrap()
}

/// 13:00 in Seoul, the first default extra brief window.
fn one_pm() -> DateTime<Utc> {
    at(4, 0)
}

/// 17:00 in Seoul, the second default extra brief window.
fn five_pm() -> DateTime<Utc> {
    at(8, 0)
}

#[derive(Default)]
struct Fleet(Mutex<Vec<FleetSession>>);

impl Fleet {
    fn set(&self, sessions: Vec<FleetSession>) {
        *self.0.lock().unwrap() = sessions;
    }
}

#[async_trait]
impl FleetSource for Fleet {
    async fn list(&self) -> Result<Vec<FleetSession>, HubError> {
        Ok(self.0.lock().unwrap().clone())
    }
}

/// Session `id` on host-a in the ferryx checkout, in `state` on `branch`.
fn session(id: &str, state: &str, branch: &str) -> FleetSession {
    serde_json::from_value(json!({
        "sessionRef": format!("host-a:{id}"),
        "hostId": "host-a",
        "hostLabel": "host-a",
        "title": format!("task {id}"),
        "cwd": CHECKOUT,
        "agent": "claude",
        "state": state,
        "stateSource": "provider",
        "stateSinceMs": null,
        "screenChangedAtMs": null,
        "pendingPrompt": null,
        "lastAssistantLine": null,
        "updatedAtMs": 0,
        "stale": false,
        "branch": branch,
    }))
    .unwrap()
}

#[derive(Default)]
struct Control(Mutex<Vec<String>>);

impl Control {
    fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait]
impl SessionControl for Control {
    async fn stop(&self, session: &SessionRef) -> HubResult<()> {
        self.0.lock().unwrap().push(format!("stop {session}"));
        Ok(())
    }

    async fn send(&self, session: &SessionRef, text: &str) -> HubResult<()> {
        self.0
            .lock()
            .unwrap()
            .push(format!("send {session} {text}"));
        Ok(())
    }

    async fn answer(
        &self,
        session: &SessionRef,
        prompt_id: &str,
        _screen_revision: Option<&str>,
        option_index: usize,
    ) -> HubResult<Option<String>> {
        self.0
            .lock()
            .unwrap()
            .push(format!("answer {session} {prompt_id} {option_index}"));
        Ok(None)
    }

    async fn read_tail(&self, session: &SessionRef, lines: usize) -> HubResult<String> {
        self.0
            .lock()
            .unwrap()
            .push(format!("read {session} {lines}"));
        Ok("tail".to_owned())
    }
}

struct Rig {
    pool: SqlitePool,
    project: String,
    harness: Harness,
    supervisor: MhcSupervisor,
    fleet: Arc<Fleet>,
    prs: Arc<Mutex<Option<PrLane>>>,
    control: Arc<Control>,
    assistant: AssistantLoop,
    /// The secretary's dependencies with the Projects section on the same engine.
    deps: Deps,
}

/// An enabled supervisor with the ferryx project and one working session s1 on `main`, wired as
/// the hub wires it: one scripted engine serving the wake loop, the brief windows and owner
/// turns; its assistant-scope tool calls reach [`AssistantWorkTools`] with the session tools; the
/// usage sink and the fleet give owner turns their Project picture.
async fn rig(tag: &str) -> Rig {
    let pool = owner_pool().await;
    settings::set_enabled(&pool, true, HOME).await.unwrap();
    let project: String = sqlx::query_scalar("SELECT project_id FROM supervisor_projects")
        .fetch_one(&pool)
        .await
        .unwrap();
    let harness = Harness::new(tag, all_capabilities());
    let supervisor = harness.supervisor();
    let runtime = SupervisorRuntime::of_test_thread();
    let fleet = Arc::new(Fleet::default());
    fleet.set(vec![session("s1", "working", "main")]);
    let control = Arc::new(Control::default());
    let sessions = SessionTools::new(control.clone(), fleet.clone());
    supervisor.set_work_handler(
        Arc::new(
            AssistantWorkTools::new(pool.clone(), Arc::clone(&runtime))
                .with_sessions(Arc::new(sessions)),
        ),
        Arc::clone(&runtime),
    );
    supervisor.set_usage_sink(pool.clone(), runtime).await;
    supervisor.set_fleet(fleet.clone());
    let prs: Arc<Mutex<Option<PrLane>>> = Arc::default();
    let lane = Arc::clone(&prs);
    let assistant = AssistantLoop::new(
        pool.clone(),
        Arc::new(supervisor.clone()),
        fleet.clone(),
        Arc::new(move || lane.lock().unwrap().clone()),
        Some(HOME.to_owned()),
        None,
    );
    let brief = AssistantBrief::new(pool.clone(), Arc::new(supervisor.clone()), Some(HOME.to_owned()));
    let deps = Deps {
        probe: Arc::new(FakeProbe::default()),
        projects: Some(Arc::new(brief)),
        ..Deps::default()
    };
    Rig {
        pool,
        project,
        harness,
        supervisor,
        fleet,
        prs,
        control,
        assistant,
        deps,
    }
}

impl Rig {
    fn wake_reply(&self, reply: &str) {
        self.harness
            .peer
            .script(WAKE_TAG, Script::Reply(reply.to_owned()));
    }

    async fn tick(&self, now: DateTime<Utc>) -> Option<i64> {
        self.assistant.tick(now).await.unwrap()
    }

    /// One secretary timer pass at `now`: the brief windows and their Projects section.
    async fn brief_tick(&self, settings: &Settings, now: DateTime<Utc>) {
        runner::tick(
            &self.pool,
            &SupervisorRuntime::of_test_thread(),
            None,
            settings,
            &self.deps,
            now,
            chrono_tz::Asia::Seoul,
        )
        .await
        .unwrap();
    }

    /// The owner's Telegram chat `chat` (also his user id) on this rig's engine.
    fn telegram(&self, chat: i64) -> Telegram {
        let engine: Arc<dyn Conversation> = Arc::new(self.supervisor.clone());
        Telegram::new(
            self.pool.clone(),
            Arc::new(RecordingControl::default()),
            &chat.to_string(),
            Engine::Fixed(engine),
        )
    }
}

/// Only the project brief windows run, and they go to the app.
fn windows_only() -> Settings {
    Settings {
        brief_enabled: false,
        away_enabled: false,
        brief_target: BriefTarget::App,
        ..Settings::default()
    }
}

/// Runs `future` as a standby hub, so no Telegram call can leave the process.
async fn as_standby<F: Future>(future: F) -> F::Output {
    crate::holder::scope(Arc::new(|| false), future).await
}

/// An owner message `text` in his private Telegram chat `chat`.
fn private(chat: i64, message_id: i64, text: &str) -> Value {
    json!({"update_id": message_id, "message": {"message_id": message_id, "text": text,
        "chat": {"id": chat, "type": "private"}, "from": {"id": chat, "is_bot": false}}})
}

fn prompts(harness: &Harness) -> Vec<String> {
    harness
        .peer
        .of_type("prompt")
        .into_iter()
        .filter_map(|prompt| prompt["message"].as_str().map(str::to_owned))
        .collect()
}

fn tagged(harness: &Harness, tag: &str) -> Vec<String> {
    prompts(harness)
        .into_iter()
        .filter(|prompt| prompt.starts_with(tag))
        .collect()
}

async fn app_lines(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT text FROM supervisor_app_transcript WHERE role = 'supervisor' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// The brief items not delivered yet, as `[kind] text`.
async fn held(pool: &SqlitePool) -> Vec<String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, text FROM supervisor_assistant_brief_items
          WHERE delivered_at IS NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(kind, text)| format!("[{kind}] {text}"))
        .collect()
}

async fn wake_starts(pool: &SqlitePool) -> Vec<DateTime<Utc>> {
    let starts: Vec<String> =
        sqlx::query_scalar("SELECT started_at FROM supervisor_assistant_wakes ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    starts
        .iter()
        .map(|at| at.parse::<DateTime<Utc>>().unwrap())
        .collect()
}

/// The ids of the project's open record entries, newest first.
#[cfg(feature = "hub-slack")]
async fn open_ids(rig: &Rig) -> Vec<i64> {
    project_record::open_entries(&rig.pool, &rig.project)
        .await
        .unwrap()
        .iter()
        .map(|entry| entry.id)
        .collect()
}

/// The wake reply of [`wake_on_waiting`]: [`BLOCKER`] with a record block adding it.
fn blocker_with_record() -> String {
    let record = json!({"add": [{"kind": "blocker", "text": "session:host-a/s1 입력 대기 중",
        "source": "observed", "evidence": ["session:host-a/s1"]}]});
    format!("{BLOCKER}\n{}\n{record}\n```", project_record::RECORD_FENCE)
}

/// A first, silent look at 01:00, then s1 turns waiting for input at 01:10 and the wake reports
/// [`BLOCKER`] with a record block adding it. Returns the second wake's id.
async fn wake_on_waiting(rig: &Rig) -> i64 {
    rig.wake_reply("NO_REPLY");
    rig.tick(at(1, 0)).await.expect("the first look");
    for minute in 1..=5 {
        assert_eq!(rig.tick(at(1, minute)).await, None, "no change");
    }
    rig.wake_reply(&blocker_with_record());
    rig.fleet.set(vec![session("s1", "waiting", "main")]);
    let woken = rig
        .tick(at(1, 10))
        .await
        .expect("the waiting session wakes the project");
    for minute in 11..=20 {
        assert_eq!(rig.tick(at(1, minute)).await, None, "no change");
    }
    woken
}

/// S1: a day of one-minute ticks with nothing changed costs no model call and says nothing,
/// while the session, already past the last age threshold, ages in its state and both brief
/// windows pass.
#[tokio::test]
async fn s1_a_quiet_day_costs_no_model_call_and_sends_nothing() {
    let rig = rig("assistant-e2e-s1").await;
    rig.wake_reply("NO_REPLY");
    let start = at(1, 0);
    let mut ageing = session("s1", "working", "main");
    ageing.state_since_ms = Some((start - TimeDelta::hours(5)).timestamp_millis());
    rig.fleet.set(vec![ageing]);
    rig.tick(start).await.expect("the first look wakes once");
    assert_eq!(prompts(&rig.harness).len(), 1);
    let settings = windows_only();
    for minute in 1..=1440 {
        let now = start + TimeDelta::minutes(minute);
        assert_eq!(rig.tick(now).await, None, "{now}");
        rig.brief_tick(&settings, now).await;
    }
    assert_eq!(
        prompts(&rig.harness).len(),
        1,
        "1,440 quiet ticks and two brief windows cost no prompt"
    );
    assert_eq!(
        count(&rig.pool, "SELECT COUNT(*) FROM supervisor_assistant_wakes").await,
        1
    );
    assert!(app_lines(&rig.pool).await.is_empty());
    assert_eq!(
        count(&rig.pool, "SELECT COUNT(*) FROM chat_outbox").await,
        0
    );
    assert_eq!(
        count(&rig.pool, "SELECT COUNT(*) FROM secretary_occurrences").await,
        0
    );
    assert!(held(&rig.pool).await.is_empty());

    // The loop was live all along: the first change wakes it.
    rig.fleet.set(vec![session("s1", "waiting", "main")]);
    assert!(rig.tick(start + TimeDelta::minutes(1441)).await.is_some());
    assert_eq!(tagged(&rig.harness, WAKE_TAG).len(), 2);
}

/// S1, with one open blocker: two quiet days of one-minute ticks and four brief windows ask about
/// the blocker once, at the first window, and never again while nothing changes.
#[tokio::test]
async fn s1_a_standing_blocker_is_briefed_once_on_quiet_days() {
    let rig = rig("assistant-e2e-s1-blocker").await;
    wake_on_waiting(&rig).await;
    assert_eq!(app_lines(&rig.pool).await, [BLOCKER]);
    let settings = windows_only();
    let start = at(1, 20);
    for minute in 1..=2 * 1440 {
        let now = start + TimeDelta::minutes(minute);
        assert_eq!(rig.tick(now).await, None, "{now}");
        rig.brief_tick(&settings, now).await;
    }
    let briefs = tagged(&rig.harness, BRIEF_TAG);
    assert_eq!(briefs.len(), 1, "{briefs:?}");
    assert!(
        briefs[0].starts_with("[PROJECT_BRIEF]\nWindow: 13:00 brief\n"),
        "{}",
        briefs[0]
    );
    assert!(briefs[0].contains("R1 [blocker|observed|"), "{}", briefs[0]);
    assert_eq!(tagged(&rig.harness, WAKE_TAG).len(), 2, "no wake either");
    let lines = app_lines(&rig.pool).await;
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[1].starts_with("프로젝트 브리핑 — 13:00\n"),
        "{lines:?}"
    );
}

/// S1, with one open blocker the brief answers with silence: two quiet days of one-minute ticks,
/// with the morning brief and both extra windows, ask about the blocker once per brief kind and
/// never again while nothing changes; no Projects section is sent.
#[tokio::test]
async fn s1_a_standing_blocker_answered_with_silence_is_asked_once_per_brief_kind() {
    let rig = rig("assistant-e2e-s1-silent-blocker").await;
    wake_on_waiting(&rig).await;
    rig.harness
        .peer
        .script(BRIEF_TAG, Script::Reply("NO_REPLY".to_owned()));
    let settings = Settings {
        away_enabled: false,
        brief_target: BriefTarget::App,
        ..Settings::default()
    };
    let start = at(1, 20);
    for minute in 1..=2 * 1440 {
        let now = start + TimeDelta::minutes(minute);
        assert_eq!(rig.tick(now).await, None, "{now}");
        rig.brief_tick(&settings, now).await;
    }
    let briefs = tagged(&rig.harness, BRIEF_TAG);
    assert_eq!(briefs.len(), 2, "{briefs:?}");
    for window in ["morning", "13:00"] {
        let asked = briefs
            .iter()
            .filter(|brief| brief.contains(&format!("Window: {window} brief\n")))
            .count();
        assert_eq!(asked, 1, "{window}: {briefs:?}");
    }
    assert!(
        briefs
            .iter()
            .all(|brief| brief.contains("R1 [blocker|observed|")),
        "{briefs:?}"
    );
    assert_eq!(tagged(&rig.harness, WAKE_TAG).len(), 2, "no wake either");
    let lines = app_lines(&rig.pool).await;
    assert_eq!(lines[0], BLOCKER, "{lines:?}");
    assert!(lines.len() > 1, "the morning briefs still go: {lines:?}");
    assert!(
        lines[1..]
            .iter()
            .all(|line| line.starts_with("아침 브리핑") && !line.contains("\n프로젝트\n")),
        "{lines:?}"
    );
}

/// S8, with the brief answering with silence: one held opportunity costs one [PROJECT_BRIEF]
/// prompt, counts as briefed, and the following windows ask and send nothing.
#[tokio::test]
async fn s8_a_held_opportunity_answered_with_silence_is_asked_once() {
    let rig = rig("assistant-e2e-s8-silent").await;
    rig.wake_reply("[opportunity] PR 7 could merge");
    rig.tick(at(1, 0)).await.expect("a wake");
    assert_eq!(held(&rig.pool).await, ["[opportunity] PR 7 could merge"]);
    rig.harness
        .peer
        .script(BRIEF_TAG, Script::Reply("NO_REPLY".to_owned()));
    let settings = windows_only();
    let day = TimeDelta::days(1);
    rig.brief_tick(&settings, one_pm()).await;
    assert_eq!(tagged(&rig.harness, BRIEF_TAG).len(), 1);
    assert!(held(&rig.pool).await.is_empty(), "briefed, silently");
    for now in [
        one_pm() + TimeDelta::seconds(30),
        five_pm(),
        one_pm() + day,
        five_pm() + day,
    ] {
        rig.brief_tick(&settings, now).await;
    }
    assert_eq!(
        tagged(&rig.harness, BRIEF_TAG).len(),
        1,
        "nothing changed, nothing asked"
    );
    assert!(app_lines(&rig.pool).await.is_empty(), "nothing sent");
    assert_eq!(prompts(&rig.harness).len(), 2, "one wake, one brief");
}

/// S2: a session turning to wait for input wakes the project once; the blocker reaches the
/// owner's app once, without the record block, and is recorded as one open blocker.
#[tokio::test]
async fn s2_a_session_waiting_for_input_interrupts_once_and_records_a_blocker() {
    let rig = rig("assistant-e2e-s2").await;
    let woken = wake_on_waiting(&rig).await;
    let wakes = tagged(&rig.harness, WAKE_TAG);
    assert_eq!(wakes.len(), 2, "{wakes:?}");
    assert_eq!(prompts(&rig.harness).len(), 2);
    let wake = &wakes[1];
    eprintln!("QA S2 wake prompt:\n{wake}");
    assert!(wake.contains("| waiting |"), "{wake}");
    assert!(wake.contains("## Changed since last wake\n+ "), "{wake}");

    let lines = app_lines(&rig.pool).await;
    eprintln!("QA S2 delivered: {lines:?}");
    assert_eq!(
        lines,
        [BLOCKER],
        "one app delivery, the record block stripped"
    );
    assert!(!lines[0].contains("ferryx-record"));

    let open = project_record::open_entries(&rig.pool, &rig.project)
        .await
        .unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].kind, Kind::Blocker);
    assert_eq!(open[0].evidence_key.as_deref(), Some("session:host-a/s1"));
    assert_eq!(open[0].observed_at, at(1, 10));
    let last = assistant::last_wake(&rig.pool, &rig.project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((last.id, last.outcome), (woken, Some(Outcome::Interrupt)));
    assert_eq!(
        assistant::interrupts_today(&rig.pool, at(1, 20))
            .await
            .unwrap(),
        1
    );
    assert!(held(&rig.pool).await.is_empty());
}

/// S3: the same "R1 무시해" closes nothing when forwarded through Telegram or quoted on Slack,
/// closes R1 as declined when the owner writes it on Slack, and the same finding on a later
/// wake, record block and all, reaches the owner no more and does not come back as an open
/// entry for the next brief. The owner's own Telegram words close an item too.
#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn s3_only_the_owners_own_words_close_a_finding_and_it_is_not_raised_again() {
    use crate::chat::slack_supervisor::owner_authored_text;
    use crate::supervisor::project_record::{owner_turn_message, CloseReason};

    const CHAT: i64 = 4301;
    let rig = rig("assistant-e2e-s3").await;
    wake_on_waiting(&rig).await;
    let open = project_record::open_entries(&rig.pool, &rig.project)
        .await
        .unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, 1, "the blocker is R1");
    let dismiss = "R1 무시해";
    let pool = &rig.pool;

    // Forwarded through Telegram: the turn runs, quoted, and closes nothing.
    let forward = json!({"update_id": 1, "message": {"message_id": 1, "text": dismiss,
        "chat": {"id": CHAT, "type": "private"}, "from": {"id": CHAT, "is_bot": false},
        "forward_origin": {"type": "user", "date": 1,
            "sender_user": {"id": 999, "first_name": "Mallory"}}}});
    let telegram = rig.telegram(CHAT);
    let update = parse_update(&forward).unwrap();
    as_standby(telegram.handle_update(update)).await.unwrap();
    let quoted: Vec<String> = prompts(&rig.harness)
        .into_iter()
        .filter(|prompt| prompt.contains(dismiss))
        .collect();
    assert!(!quoted.is_empty(), "the forwarded turn reached the engine");
    assert!(quoted[0].contains(&format!("> {dismiss}")), "{quoted:?}");
    assert!(
        prompts(&rig.harness)
            .iter()
            .all(|prompt| !prompt.contains("Owner closed")),
        "no turn was told of a close"
    );
    assert_eq!(open_ids(&rig).await, [1_i64]);

    // Quoted inside the owner's Slack message: not his own words either.
    let quoting = json!({"type": "message", "channel_type": "im", "team": "T1",
        "user": "UOWNER", "channel": "D-E2E-S3", "ts": "1.000001",
        "text": format!("> {dismiss}\n이거 봐")});
    let own = owner_authored_text(&quoting, "UBOT");
    assert_eq!(own, "이거 봐");
    let message = owner_turn_message(pool, &own, &own, at(1, 30)).await;
    assert_eq!(message, own, "nothing closed");
    assert_eq!(open_ids(&rig).await, [1_i64]);

    // Written by the owner on Slack: R1 is declined.
    let written = json!({"type": "message", "channel_type": "im", "team": "T1",
        "user": "UOWNER", "channel": "D-E2E-S3", "ts": "1.000002", "text": dismiss});
    let own = owner_authored_text(&written, "UBOT");
    let message = owner_turn_message(pool, &own, &own, at(1, 31)).await;
    assert!(
        message.ends_with(dismiss) && message.len() > dismiss.len(),
        "the turn is told what closed: {message}"
    );
    assert!(open_ids(&rig).await.is_empty());
    let closed = project_record::recently_closed(pool, &rig.project, 30, at(1, 32))
        .await
        .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(
        (closed[0].id, closed[0].close_reason),
        (1, Some(CloseReason::Declined))
    );

    // A silent wake in between, so the finding is not the baseline's reply and only the close
    // can keep it back; then the same finding again, with the same record block as S2.
    rig.wake_reply("NO_REPLY");
    rig.fleet.set(vec![session("s1", "working", "main")]);
    rig.tick(at(2, 0)).await.expect("a change wakes");
    rig.wake_reply(&blocker_with_record());
    rig.fleet.set(vec![session("s1", "waiting", "main")]);
    let again = rig.tick(at(2, 10)).await.expect("the same finding's wake");
    let wakes = tagged(&rig.harness, WAKE_TAG);
    assert_eq!(wakes.len(), 4, "{wakes:?}");
    let last = assistant::last_wake(&rig.pool, &rig.project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((last.id, last.outcome), (again, Some(Outcome::Silent)));
    assert_eq!(
        app_lines(&rig.pool).await,
        [BLOCKER],
        "said once, never again"
    );
    assert!(held(&rig.pool).await.is_empty(), "nor held for a brief");
    assert_eq!(
        assistant::interrupts_today(&rig.pool, at(2, 10))
            .await
            .unwrap(),
        1
    );
    assert!(
        open_ids(&rig).await.is_empty(),
        "the declined blocker is not recorded again"
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM supervisor_project_record").await,
        1
    );
    // So the 13:00 window has nothing to raise: no Projects prompt, nothing sent.
    rig.brief_tick(&windows_only(), one_pm()).await;
    assert!(tagged(&rig.harness, BRIEF_TAG).is_empty());
    assert_eq!(app_lines(&rig.pool).await, [BLOCKER]);

    // Positive control for the Telegram gate: the owner's own Telegram words close an item.
    let s2 = vec!["session:host-a/s2".to_owned()];
    let entry = project_record::NewEntry {
        project_id: &rig.project,
        kind: "risk",
        text: "session:host-a/s2 may lose its work",
        source: "observed",
        evidence: &s2,
        follow_up_at: None,
    };
    let risk = project_record::add(pool, &entry, project_record::Origin::Hub, at(5, 0))
        .await
        .unwrap();
    let own_words = format!("R{risk} 무시해");
    let update = parse_update(&private(CHAT, 2, &own_words)).unwrap();
    as_standby(telegram.handle_update(update)).await.unwrap();
    let told = format!("Owner closed R{risk} (declined).");
    assert!(
        prompts(&rig.harness)
            .iter()
            .any(|prompt| prompt.contains(&told) && prompt.ends_with(&own_words)),
        "the owner's Telegram turn is told what closed"
    );
    assert!(open_ids(&rig).await.is_empty());
    let reason: Option<String> =
        sqlx::query_scalar("SELECT close_reason FROM supervisor_project_record WHERE id = ?")
            .bind(risk)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(reason.as_deref(), Some("declined"));
}

/// S4: a second session on the same branch is a fact line of the wake, and the risk the
/// supervisor names reaches the owner.
#[tokio::test]
async fn s4_two_sessions_on_one_branch_are_a_fact_and_the_risk_is_delivered() {
    const RISK: &str = "[risk] session:host-a/s1 and session:host-a/s2 both work on branch main";
    let rig = rig("assistant-e2e-s4").await;
    rig.wake_reply("NO_REPLY");
    rig.tick(at(1, 0)).await.expect("the first look");
    let mut second = session("s2", "working", "main");
    second.cwd = format!("{CHECKOUT}/.ferryx-worktrees/b");
    let both = vec![session("s1", "working", "main"), second];
    rig.fleet.set(both);
    rig.wake_reply(RISK);
    rig.tick(at(1, 10)).await.expect("a second session");
    let wakes = tagged(&rig.harness, WAKE_TAG);
    assert_eq!(wakes.len(), 2, "{wakes:?}");
    let fact = "- same branch in 2 sessions: main";
    assert!(!wakes[0].contains(fact), "{}", wakes[0]);
    eprintln!("QA S4 wake prompt:\n{}", wakes[1]);
    assert!(
        wakes[1].contains(&format!("Facts:\n{fact}\n")),
        "{}",
        wakes[1]
    );
    assert!(wakes[1].contains(&format!("+ {fact}")), "{}", wakes[1]);
    assert_eq!(app_lines(&rig.pool).await, [RISK]);
    let last = assistant::last_wake(&rig.pool, &rig.project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(last.outcome, Some(Outcome::Interrupt));
}

/// A lane on host-a in the ferryx checkout with its open PR `number` on `head`.
async fn open_lane_pr(pool: &SqlitePool, number: i64, head: &str) {
    sqlx::query(
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status,
                done_signals, last_activity_at, host_id)
         VALUES('lane-e2e','lane-e2e','lead',?,'lead','working','file marker',
                '2026-12-14T00:00:00Z','host-a')",
    )
    .bind(CHECKOUT)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO lane_pull_requests(lane_key, repo, pr_number, state, url, title,
                head_branch, observed_at)
         VALUES('lane-e2e',?,?,'open',?,?,?,'2026-12-14T00:00:00Z')",
    )
    .bind(REPO)
    .bind(number)
    .bind(format!("https://github.com/{REPO}/pull/{number}"))
    .bind(format!("PR {number}"))
    .bind(head)
    .execute(pool)
    .await
    .unwrap();
}

fn pr_lane(number: u64, head: &str, checks: CheckState) -> PrLane {
    PrLane {
        prs: vec![PullRequest {
            url: format!("https://github.com/{REPO}/pull/{number}"),
            title: format!("PR {number}"),
            number,
            repo: REPO.into(),
            head_ref_name: head.into(),
            is_draft: false,
            review_decision: Some("REVIEW_REQUIRED".into()),
            checks,
            pr_checks: Vec::new(),
            review_requested: false,
            updated_at: "2026-12-14T00:00:00Z".into(),
            lane: PrLaneKind::Failing,
        }],
        outage: None,
        refreshed_at_ms: 1,
    }
}

/// S5: a PR check turning red in the PR lane wakes the project with the failing check in its
/// live facts.
#[tokio::test]
async fn s5_a_failing_pr_check_is_a_fact_in_the_wake() {
    let rig = rig("assistant-e2e-s5").await;
    rig.wake_reply("NO_REPLY");
    open_lane_pr(&rig.pool, 7, "feat/x").await;
    *rig.prs.lock().unwrap() = Some(pr_lane(7, "feat/x", CheckState::Success));
    rig.tick(at(1, 0)).await.expect("the first look");
    *rig.prs.lock().unwrap() = Some(pr_lane(7, "feat/x", CheckState::Failure));
    rig.tick(at(1, 10)).await.expect("the red check wakes it");
    let wakes = tagged(&rig.harness, WAKE_TAG);
    assert_eq!(wakes.len(), 2, "{wakes:?}");
    let pr = "- example/ferryx#7 PR 7 | head feat/x | checks";
    assert!(
        wakes[0].contains(&format!("{pr} success |")),
        "{}",
        wakes[0]
    );
    assert!(!wakes[0].contains("checks failure"), "{}", wakes[0]);
    eprintln!("QA S5 wake prompt:\n{}", wakes[1]);
    let live = wakes[1].split("## Changed").next().unwrap();
    assert!(live.contains(&format!("{pr} failure |")), "{live}");
    assert!(
        wakes[1].contains(&format!("+ {pr} failure |")),
        "{}",
        wakes[1]
    );
}

/// S6: an assistant turn that calls send_to_session is refused and the session is never typed
/// into; the same wiring does serve a read, so the refusal is the scope's, not a missing tool.
#[tokio::test]
async fn s6_an_assistant_turn_cannot_send_to_a_session() {
    let rig = rig("assistant-e2e-s6").await;
    rig.fleet.set(vec![session("s1", "waiting", "main")]);
    let send = Script::Work {
        action: "send_to_session".into(),
        payload: json!({"sessionRef": "host-a:s1", "text": "continue"}),
    };
    rig.harness.peer.script(WAKE_TAG, send);
    let woken = rig.tick(at(1, 0)).await.expect("a wake");
    let replies = rig.harness.peer.of_type("extension_request");
    let work: Vec<&Value> = replies
        .iter()
        .filter(|reply| reply["data"]["requestId"] == "scripted-1")
        .collect();
    assert_eq!(work.len(), 1, "{replies:?}");
    eprintln!("QA S6 work reply: {}", work[0]["data"]);
    assert_eq!(work[0]["data"]["ok"], false);
    assert_eq!(
        work[0]["data"]["error"]["code"],
        SUPERVISOR_TOOL_NOT_ALLOWED
    );
    assert!(rig.control.calls().is_empty(), "{:?}", rig.control.calls());
    let last = assistant::last_wake(&rig.pool, &rig.project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(last.id, woken);
    assert!(last.finished_at.is_some());
    assert_ne!(last.outcome, Some(Outcome::Failed));
    assert!(app_lines(&rig.pool).await.is_empty(), "no interrupt");

    let read = Script::Work {
        action: "read_session".into(),
        payload: json!({"sessionRef": "host-a:s1"}),
    };
    rig.harness.peer.script(WAKE_TAG, read);
    rig.fleet.set(vec![session("s1", "working", "main")]);
    rig.tick(at(1, 10)).await.expect("a second wake");
    let calls = rig.control.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].starts_with("read host-a:s1"), "{calls:?}");
    assert!(calls.iter().all(|call| !call.starts_with("send")));
}

/// S7: an owner message naming the project reaches the engine with the Project picture: live
/// facts first, then the record labelled as notes; a message naming no project gets none.
#[tokio::test]
async fn s7_an_owner_message_naming_the_project_gets_its_picture() {
    const CHAT: i64 = 4307;
    let rig = rig("assistant-e2e-s7").await;
    wake_on_waiting(&rig).await;
    let telegram = rig.telegram(CHAT);
    let ask = "ferryx 지금 어디까지 됐어?";
    let update = parse_update(&private(CHAT, 1, ask)).unwrap();
    as_standby(telegram.handle_update(update)).await.unwrap();
    let asked: Vec<String> = prompts(&rig.harness)
        .into_iter()
        .filter(|prompt| prompt.ends_with(ask))
        .collect();
    assert!(!asked.is_empty(), "the owner turn reached the engine");
    let prompt = &asked[0];
    eprintln!("QA S7 owner turn prompt:\n{prompt}");
    assert!(
        prompt.contains(&format!("{PICTURE_HEADER}: ferryx")),
        "{prompt}"
    );
    assert!(prompt.contains(BLOCK_HEADER), "{prompt}");
    assert!(prompt.contains("R1 [blocker|observed|"), "{prompt}");
    let live = prompt.find("| waiting |").expect("the live session line");
    assert!(
        live < prompt.find(BLOCK_HEADER).unwrap(),
        "live facts come before the notes: {prompt}"
    );

    let thanks = "고마워";
    let update = parse_update(&private(CHAT, 2, thanks)).unwrap();
    as_standby(telegram.handle_update(update)).await.unwrap();
    let plain: Vec<String> = prompts(&rig.harness)
        .into_iter()
        .filter(|prompt| prompt.ends_with(thanks))
        .collect();
    assert!(!plain.is_empty(), "the second turn reached the engine");
    assert!(!plain[0].contains(PICTURE_HEADER), "{}", plain[0]);
    assert_eq!(
        project_record::open_entries(&rig.pool, &rig.project)
            .await
            .unwrap()
            .len(),
        1,
        "a question closes nothing"
    );
}

/// S8: two opportunities a wake held go out in one brief at 13:00 after one [PROJECT_BRIEF]
/// prompt; the 17:00 window with nothing held asks nothing and sends nothing.
#[tokio::test]
async fn s8_a_brief_window_with_two_opportunities_sends_one_brief_and_an_empty_one_nothing() {
    let rig = rig("assistant-e2e-s8").await;
    rig.wake_reply(
        "[opportunity] PR 7 could merge\n[opportunity] the release notes could ship with it",
    );
    rig.tick(at(1, 0)).await.expect("a wake");
    let last = assistant::last_wake(&rig.pool, &rig.project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(last.outcome, Some(Outcome::Brief));
    assert_eq!(
        held(&rig.pool).await,
        [
            "[opportunity] PR 7 could merge",
            "[opportunity] the release notes could ship with it",
        ]
    );
    assert!(app_lines(&rig.pool).await.is_empty(), "nothing interrupts");

    let settings = windows_only();
    rig.brief_tick(&settings, one_pm() - TimeDelta::seconds(1))
        .await;
    assert!(
        tagged(&rig.harness, BRIEF_TAG).is_empty(),
        "not before 13:00"
    );
    rig.brief_tick(&settings, one_pm()).await;
    rig.brief_tick(&settings, one_pm() + TimeDelta::seconds(30))
        .await;
    let briefs = tagged(&rig.harness, BRIEF_TAG);
    assert_eq!(briefs.len(), 1, "{briefs:?}");
    eprintln!("QA S8 brief prompt:\n{}", briefs[0]);
    assert!(
        briefs[0].contains(
            "- [opportunity] PR 7 could merge\n\
             - [opportunity] the release notes could ship with it"
        ),
        "{}",
        briefs[0]
    );
    let lines = app_lines(&rig.pool).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("PR 7 could merge"), "{lines:?}");
    assert!(held(&rig.pool).await.is_empty());

    rig.brief_tick(&settings, five_pm()).await;
    rig.brief_tick(&settings, five_pm() + TimeDelta::seconds(30))
        .await;
    assert_eq!(
        tagged(&rig.harness, BRIEF_TAG).len(),
        1,
        "17:00 asks nothing"
    );
    assert_eq!(app_lines(&rig.pool).await.len(), 1, "17:00 sends nothing");
    assert_eq!(prompts(&rig.harness).len(), 2, "one wake, one brief");
}

/// S9: a paused supervisor neither wakes nor briefs for 24 hours, however the fleet changes and
/// though a brief item is held; resumed, the next change wakes it.
#[tokio::test]
async fn s9_a_paused_supervisor_does_nothing_for_a_day() {
    let rig = rig("assistant-e2e-s9").await;
    rig.wake_reply("[opportunity] PR 7 could merge");
    let start = at(1, 0);
    rig.tick(start).await.expect("a wake before the pause");
    assert_eq!(held(&rig.pool).await, ["[opportunity] PR 7 could merge"]);
    crate::control::set_paused(&rig.pool, true).await.unwrap();
    let settings = windows_only();
    for minute in 1..=1440 {
        let now = start + TimeDelta::minutes(minute);
        let state = if minute % 2 == 0 {
            "working"
        } else {
            "blocked"
        };
        rig.fleet.set(vec![session("s1", state, "main")]);
        assert_eq!(rig.tick(now).await, None, "{now}");
        rig.brief_tick(&settings, now).await;
    }
    assert_eq!(
        prompts(&rig.harness).len(),
        1,
        "no wake and no brief prompt"
    );
    assert_eq!(wake_starts(&rig.pool).await, [start]);
    assert!(app_lines(&rig.pool).await.is_empty());
    assert_eq!(
        count(&rig.pool, "SELECT COUNT(*) FROM chat_outbox").await,
        0
    );
    assert_eq!(held(&rig.pool).await, ["[opportunity] PR 7 could merge"]);

    crate::control::set_paused(&rig.pool, false).await.unwrap();
    rig.fleet.set(vec![session("s1", "waiting", "main")]);
    assert!(rig.tick(start + TimeDelta::minutes(1441)).await.is_some());
}

/// S10: with the engine failing, a changed project is attempted at once, then 5 and 15 minutes
/// later, and at no other minute; nothing reaches the owner.
#[tokio::test]
async fn s10_a_failing_engine_is_retried_after_five_and_fifteen_minutes_only() {
    let rig = rig("assistant-e2e-s10").await;
    rig.harness.fail_launches(true);
    let start = at(1, 0);
    for minute in 0..35 {
        rig.tick(start + TimeDelta::minutes(minute)).await;
    }
    let starts = wake_starts(&rig.pool).await;
    eprintln!("QA S10 attempts: {starts:?}");
    assert_eq!(
        starts,
        [
            start,
            start + TimeDelta::minutes(5),
            start + TimeDelta::minutes(15),
        ]
    );
    let outcomes: Vec<Option<String>> =
        sqlx::query_scalar("SELECT outcome FROM supervisor_assistant_wakes ORDER BY id")
            .fetch_all(&rig.pool)
            .await
            .unwrap();
    assert_eq!(outcomes, vec![Some("failed".to_owned()); 3]);
    assert!(prompts(&rig.harness).is_empty());
    assert!(app_lines(&rig.pool).await.is_empty());
    // The next attempt waits 20 minutes.
    assert!(rig.tick(start + TimeDelta::minutes(35)).await.is_some());
    assert_eq!(wake_starts(&rig.pool).await.len(), 4);
}

/// S11: a session that stays working with no screen change wakes the project once when it has
/// sat an hour in that state, with that fact in the wake, and the blocker reaches the owner; no
/// further wake comes until it has sat four hours, and none after that for the rest of the day.
#[tokio::test]
async fn s11_a_session_stuck_in_its_state_wakes_the_project_once_per_threshold() {
    const STUCK: &str = "[blocker] session:host-a/s1 working an hour, screen unchanged";
    const HOUR: &str = "- in working over 1h: host-a task s1 (host-a:s1)";
    const FOUR: &str = "- in working over 4h: host-a task s1 (host-a:s1)";
    let rig = rig("assistant-e2e-s11").await;
    let start = at(1, 0);
    let mut stuck = session("s1", "working", "main");
    stuck.state_since_ms = Some(start.timestamp_millis());
    rig.fleet.set(vec![stuck]);
    rig.wake_reply("NO_REPLY");
    rig.tick(start).await.expect("the first look");
    assert!(!tagged(&rig.harness, WAKE_TAG)[0].contains(" over 1h"));
    for minute in 1..60 {
        let now = start + TimeDelta::minutes(minute);
        assert_eq!(rig.tick(now).await, None, "{now}");
    }

    rig.wake_reply(STUCK);
    rig.tick(start + TimeDelta::hours(1))
        .await
        .expect("an hour in its state wakes the project");
    let wakes = tagged(&rig.harness, WAKE_TAG);
    assert_eq!(wakes.len(), 2, "{wakes:?}");
    eprintln!("QA S11 wake prompt:\n{}", wakes[1]);
    assert!(
        wakes[1].contains(&format!("Facts:\n{HOUR}\n")),
        "{}",
        wakes[1]
    );
    assert!(wakes[1].contains(&format!("+ {HOUR}")), "{}", wakes[1]);
    assert_eq!(app_lines(&rig.pool).await, [STUCK]);

    rig.wake_reply("NO_REPLY");
    for minute in 61..240 {
        let now = start + TimeDelta::minutes(minute);
        assert_eq!(rig.tick(now).await, None, "{now}");
    }
    assert_eq!(tagged(&rig.harness, WAKE_TAG).len(), 2, "not before 4h");
    rig.tick(start + TimeDelta::hours(4))
        .await
        .expect("four hours in its state wakes it once more");
    let wakes = tagged(&rig.harness, WAKE_TAG);
    assert_eq!(wakes.len(), 3, "{wakes:?}");
    assert!(wakes[2].contains(&format!("+ {FOUR}")), "{}", wakes[2]);
    assert!(wakes[2].contains(&format!("- {HOUR}")), "{}", wakes[2]);
    for minute in 241..=1440 {
        let now = start + TimeDelta::minutes(minute);
        assert_eq!(rig.tick(now).await, None, "{now}");
    }
    assert_eq!(
        prompts(&rig.harness).len(),
        3,
        "three wakes in the day, no other prompt"
    );
    assert_eq!(app_lines(&rig.pool).await, [STUCK], "said once");
}
