use std::sync::atomic::{AtomicUsize, Ordering};

use ferryx_hub_engine::supervisor::app_work::*;
use ferryx_hub_engine::error::Result as HubResult;
use ferryx_hub_engine::supervisor::panel_contract::{FleetSession, PendingPrompt, SessionControl, SessionRef};
use ferryx_hub_engine::supervisor::session_tools::FleetSource;
use ferryx_hub_engine::supervisor::{bind_project_host, create_project, ensure_identity};

const OWNER: &str = "desktop:owner";
const WORK: &str = "Create result.txt containing READY. Run the verifier.";

/// A test gate that allows exactly the intended answer (option 0 of the fixture prompt).
struct AllowFirstOption;

#[async_trait]
impl ferryx_hub_engine::supervisor::session_tools::AnswerGate for AllowFirstOption {
    async fn allow(
        &self,
        _session: &ferryx_hub_engine::supervisor::panel_contract::FleetSession,
        _prompt: &ferryx_hub_engine::supervisor::panel_contract::PendingPrompt,
        option_index: usize,
    ) -> std::result::Result<(), String> {
        (option_index == 0)
            .then_some(())
            .ok_or_else(|| "only option 0 is allowed here".to_owned())
    }
}

async fn owner_pool() -> SqlitePool {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let identity = ensure_identity(&pool, OWNER).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/example/ferryx",
    )
    .await
    .unwrap();
    bind_project_host(
        &pool,
        &project.project_id,
        "host-a",
        "/home/owner/code/ferryx/.git",
    )
    .await
    .unwrap();
    pool
}

async fn goals(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goals")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[derive(Default)]
struct FakeControl {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl SessionControl for FakeControl {
    async fn stop(&self, session: &SessionRef) -> HubResult<()> {
        self.calls.lock().unwrap().push(format!("stop {session}"));
        Ok(())
    }

    async fn send(&self, session: &SessionRef, text: &str) -> HubResult<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("send {session} {text}"));
        Ok(())
    }

    async fn answer(
        &self,
        session: &SessionRef,
        prompt_id: &str,
        screen_revision: Option<&str>,
        option_index: usize,
    ) -> HubResult<Option<String>> {
        self.calls.lock().unwrap().push(format!(
            "answer {session} {prompt_id} {screen_revision:?} {option_index}"
        ));
        Ok(None)
    }

    async fn read_tail(&self, session: &SessionRef, lines: usize) -> HubResult<String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("read {session} {lines}"));
        Ok("tail".to_owned())
    }
}

struct FakeFleet(Vec<FleetSession>);

#[async_trait]
impl FleetSource for FakeFleet {
    async fn list(&self) -> HubResult<Vec<FleetSession>> {
        Ok(self.0.clone())
    }
}

fn fleet_session() -> FleetSession {
    FleetSession {
        session_ref: SessionRef::new("mac", "s1"),
        host_id: "mac".into(),
        host_label: "This Mac".into(),
        title: "task".into(),
        cwd: "/work".into(),
        agent: "claude".into(),
        state: "blocked".into(),
        state_source: "provider".into(),
        screen_readable: true,
        event_sequence: None,
        fault_id: None,
        fault_at_ms: None,
        agent_reported_at_ms: None,
        output_at_ms: None,
        screen_working: None,
        state_since_ms: None,
        screen_changed_at_ms: None,
        pending_prompt: Some(PendingPrompt {
            origin: ferryx_hub_engine::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p-s1".into(),
            kind: "approval".into(),
            question: "Run the unit tests?".into(),
            command: None,
            options: vec!["Allow".into(), "Deny".into()],
            screen_revision: Some("r1".into()),
        }),
        last_assistant_line: None,
        updated_at_ms: 1,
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

fn with_sessions(pool: &SqlitePool) -> (Arc<FakeControl>, AppWorkTools, Vec<FleetSession>) {
    let fleet = vec![fleet_session()];
    let control = Arc::new(FakeControl::default());
    let sessions = SessionTools::new(control.clone(), Arc::new(FakeFleet(fleet.clone())))
        .with_gate(Arc::new(AllowFirstOption));
    (
        control,
        AppWorkTools::new(
            pool.clone(),
            ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        )
        .with_sessions(Arc::new(sessions)),
        fleet,
    )
}

fn request(scope: ConversationScope, turn: Option<u64>, call: WorkToolCall) -> WorkToolRequest {
    WorkToolRequest {
        engine_corrects: false,
        request_id: "req".into(),
        scope,
        turn,
        call,
    }
}

fn app(turn: Option<u64>, call: WorkToolCall) -> WorkToolRequest {
    request(app_scope(), turn, call)
}

fn submit() -> WorkToolCall {
    WorkToolCall::Submit {
        title: "Write result.txt".into(),
        requirements: vec![
            "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
        ],
        worker: WorkerPreference::Any,
        project: None,
        cwd: None,
        checks: Vec::new(),
    }
}

fn submit_hinted(project: &str) -> WorkToolCall {
    match submit() {
        WorkToolCall::Submit {
            title,
            requirements,
            worker,
            cwd,
            checks,
            ..
        } => WorkToolCall::Submit {
            title,
            requirements,
            worker,
            project: Some(project.into()),
            cwd,
            checks,
        },
        other => other,
    }
}

fn session_calls() -> Vec<WorkToolCall> {
    let session_ref = SessionRef::new("mac", "s1");
    vec![
        WorkToolCall::ListSessions,
        WorkToolCall::ReadSession {
            session_ref: session_ref.clone(),
            lines: 5,
        },
        WorkToolCall::AnswerPrompt {
            session_ref: session_ref.clone(),
            prompt_id: "p-s1".into(),
            screen_revision: Some("r1".into()),
            option_index: 0,
        },
        WorkToolCall::SendToSession {
            session_ref: session_ref.clone(),
            text: "continue".into(),
        },
        WorkToolCall::StopSession { session_ref },
    ]
}

fn handover_turn_seeded(owner_text: &str, mentions: Vec<SessionRef>) -> AppTurnGuard {
    AppTurnGuard::begin_with_mentions(
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread().turns(),
        "req-handover",
        owner_text,
        mentions,
    )
}

/// The ownership loop's pause key of one goal, as the pass reads it.
async fn pause_key(pool: &SqlitePool, goal_id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(format!(
            "{}{goal_id}",
            ferryx_hub_engine::supervisor::ownership::PAUSE_KEY_PREFIX
        ))
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// Three projects on two hosts, so a rule that guesses shows up as a wrong goal.
async fn many_project_pool() -> SqlitePool {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let identity = ensure_identity(&pool, OWNER).await.unwrap();
    for (name, repo) in [
        ("ferryx", "github.com/example/ferryx"),
        ("other", "github.com/example/other"),
        ("pane", "github.com/example/pane"),
    ] {
        let project = create_project(&pool, &identity.supervisor_id, name, repo)
            .await
            .unwrap();
        bind_project_host(
            &pool,
            &project.project_id,
            "host-a",
            &format!("/home/owner/code/{name}/.git"),
        )
        .await
        .unwrap();
    }
    pool
}

fn project_id_of<'a>(projects: &'a [(String, String)], name: &str) -> &'a str {
    &projects
        .iter()
        .find(|(_, project_name)| project_name == name)
        .unwrap()
        .0
}

async fn projects(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT project_id, name FROM supervisor_projects ORDER BY name")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn goal_target(pool: &SqlitePool) -> (String, String) {
    sqlx::query_as(
        "SELECT g.project_id, b.host_id FROM supervisor_goals g
               JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

fn fleet_with(session_ref: SessionRef, host_id: &str, cwd: &str) -> Vec<FleetSession> {
    let mut session = fleet_session();
    session.session_ref = session_ref;
    session.host_id = host_id.to_owned();
    session.cwd = cwd.to_owned();
    vec![session]
}

fn tools_with_fleet(pool: &SqlitePool, fleet: Vec<FleetSession>) -> AppWorkTools {
    let sessions = SessionTools::new(Arc::new(FakeControl::default()), Arc::new(FakeFleet(fleet)));
    AppWorkTools::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
    )
    .with_sessions(Arc::new(sessions))
}

/// The project question the owner currently owes, if any.
async fn asked_project(pool: &SqlitePool) -> Option<String> {
    ferryx_hub_engine::supervisor::app_work::project_question(pool, OWNER).await.unwrap()
}

#[derive(Default)]
struct OtherScope {
    calls: AtomicUsize,
}

#[async_trait]
impl WorkToolHandler for OtherScope {
    async fn handle(&self, _request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "handledBy": "slack" }))
    }
}

fn correct(goal_id: &str, text: &str) -> WorkToolCall {
    WorkToolCall::Correct {
        goal_id: goal_id.into(),
        text: text.into(),
    }
}

async fn latest_instruction(pool: &SqlitePool, goal_id: &str) -> (i64, String, String) {
    sqlx::query_as(
        "SELECT goal_revision, state, instruction FROM supervisor_dispatches
              WHERE goal_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(goal_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn refusal(requirements: &[&str], checks: &[Value]) -> WorkToolRejection {
    let requirements: Vec<String> = requirements.iter().map(|text| (*text).to_owned()).collect();
    requirements_from_call(&requirements, checks, MissingCheck::Refuse)
        .expect_err("the submit is refused")
}

mod project;
mod requirements;
mod tools;
