use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::supervisor::work_call::parse_work_call;
use crate::supervisor::work_router::{WorkScopeKind, WorkToolRouter};
use crate::supervisor::{bind_project_host, create_project, ensure_identity};

const OWNER: &str = "desktop:owner";
const MEMBER: &str = "slack:T1:UMEMBER";

struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "the test credential folder was not removed");
            }
        }
    }
}

struct Hub {
    pool: SqlitePool,
    registry: &'static Registry,
    tools: Arc<PaneTools>,
    reconciled: Vec<ReconciledTurn>,
    member: Arc<AtomicBool>,
}

async fn owned_pool() -> SqlitePool {
    let pool = crate::storage::memory().await.unwrap();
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

/// One hub generation on `pool`, its credential files under `root`.
async fn hub_on(pool: &SqlitePool, root: &Path) -> Hub {
    hub_with(pool, root, None).await
}

/// [`hub_on`] whose pane sessions also serve the session tools over `sessions`.
async fn hub_with(pool: &SqlitePool, root: &Path, sessions: Option<Arc<SessionTools>>) -> Hub {
    let runtime = SupervisorRuntime::new();
    let registry: &'static Registry = Box::leak(Box::default());
    let mut router = WorkToolRouter::default();
    let work = PaneWorkTools::new(pool.clone(), Arc::clone(&runtime));
    let work = match sessions {
        Some(sessions) => work.with_sessions(sessions),
        None => work,
    };
    router.register(WorkScopeKind::PaneSession, Arc::new(work));
    registry.install(Arc::new(router));
    let member = Arc::new(AtomicBool::new(true));
    let admitted = Arc::clone(&member);
    let tools = PaneTools::new(pool.clone(), runtime, registry, root.to_path_buf()).with_admission(
        Arc::new(move |principal| principal == MEMBER && admitted.load(Ordering::SeqCst)),
    );
    let (tools, reconciled) = install(tools).await.unwrap();
    Hub {
        pool: pool.clone(),
        registry,
        tools,
        reconciled,
        member,
    }
}

fn root() -> Root {
    Root(std::env::temp_dir().join(format!("pane-tools-{}", uuid::Uuid::new_v4())))
}

/// The credential the pane reads from the file its MCP entry names.
fn credential(issued: &IssuedTools) -> String {
    let args = &issued.mcp[0].args;
    let flag = args
        .iter()
        .position(|arg| arg == core_tools::CREDENTIAL_FILE_FLAG)
        .expect("the MCP entry names the credential file");
    std::fs::read_to_string(&args[flag + 1]).expect("credential file")
}

fn opened<'a>(session: &'a str, request_id: &'a str, requester: Requester) -> OpenTurn<'a> {
    OpenTurn {
        session,
        request_id,
        requester,
        adapter: ChannelProvider::DESKTOP,
        text: "Create result.txt containing READY in ferryx.",
        resumes: false,
        hub_event: false,
        binding_id: None,
    }
}

fn owner() -> Requester {
    Requester::Person(OWNER.into())
}

fn member() -> Requester {
    Requester::Person(MEMBER.into())
}

async fn call(
    hub: &Hub,
    credential: &str,
    tool: Option<&str>,
    arguments: Value,
) -> Result<Value, WorkToolRejection> {
    hub.registry
        .dispatch(&json!({"credential": credential, "tool": tool, "arguments": arguments}))
        .await
        .map(|answer| answer.value)
        .map_err(|failure| WorkToolRejection::new(&failure.code, &failure.message))
}

fn submit() -> Value {
    json!({"title": "Write result.txt",
        "requirements": ["result.txt contains READY | check: command [\"cargo\",\"test\"]"],
        "project": "ferryx"})
}

fn listed(tools: &Value) -> Vec<String> {
    tools["tools"]
        .as_array()
        .expect("tool list")
        .iter()
        .map(|tool| tool["name"].as_str().expect("name").to_owned())
        .collect()
}

#[tokio::test]
async fn a_turn_allows_its_tools_and_its_work_names_the_message_and_requester() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let issued = hub.tools.issue("default").await.unwrap();
    let secret = credential(&issued);
    // The env names only where the hub and its daemon are (`core_tools::hub_location`, for a
    // pane whose home is private); the credential is never in it.
    assert!(!issued.mcp[0]
        .env
        .iter()
        .any(|(_, value)| value.contains(&secret)));
    assert!(!issued.mcp[0].args.iter().any(|arg| arg.contains(&secret)));
    assert!(!issued.cli_instructions.contains(&secret));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = &issued.mcp[0].args[2];
        let mode = std::fs::metadata(file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    hub.tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    let submitted = call(&hub, &secret, Some("supervisor_submit"), submit())
        .await
        .unwrap();
    assert_eq!(submitted["outcome"], "admitted", "{submitted}");
    let goal = submitted["receipt"]["goal_id"].as_str().unwrap();
    let origin = work_origin(&hub.pool, goal).await.unwrap().unwrap();
    assert_eq!(
        origin,
        WorkOrigin {
            session: "default".into(),
            request_id: "req-1".into(),
            requester: owner(),
        }
    );
    let closed = hub
        .tools
        .close_turn("req-1", TurnEnd::Completed)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(closed.record.outcomes.len(), 1);
}

/// The hub's tool server a pane session is handed (the only one: channel, person and job panes
/// get no other hub server, webhook panes none) offers no remote desktop or browser tool, and a
/// call naming one with the pane's own credential, inside its turn, is refused: the hub never
/// runs its trusted `rd_bridge` child for a pane.
#[tokio::test]
async fn a_pane_credential_reaches_no_remote_desktop_or_browser_tool_of_the_hub() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let issued = hub.tools.issue("default").await.unwrap();
    assert_eq!(issued.mcp.len(), 1, "one tool server");
    let secret = credential(&issued);
    hub.tools
        .open_turn(opened("default", "req-rd", owner()))
        .await
        .unwrap();
    let names = listed(&call(&hub, &secret, None, Value::Null).await.unwrap());
    assert!(
        !names
            .iter()
            .any(|name| name.starts_with("rd") || name.starts_with("browser")),
        "{names:?}"
    );
    for tool in ["rd.status", "rd.act", "rd.screenshot", "browser.navigate"] {
        let refused = call(
            &hub,
            &secret,
            Some(tool),
            json!({"kind": "click", "x": 1, "y": 1}),
        )
        .await
        .expect_err(tool);
        assert!(!refused.code.is_empty(), "{tool}: {refused:?}");
    }
    hub.tools
        .close_turn("req-rd", TurnEnd::Completed)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_call_between_turns_is_refused_and_a_turn_closes_once() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    // An agent lists its tools when it starts, before any turn (E2E-10); it calls none then.
    let early = call(&hub, &secret, None, Value::Null).await.unwrap();
    assert_eq!(listed(&early).len(), core_tools::TOOLS.len());
    let before = call(&hub, &secret, Some("supervisor_status"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(before.code, "UNAUTHORIZED");
    let stranger = call(&hub, "not-a-credential", None, Value::Null)
        .await
        .unwrap_err();
    assert_eq!(stranger.code, "UNAUTHORIZED");
    hub.tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    assert!(call(&hub, &secret, None, Value::Null).await.is_ok());
    let second = hub
        .tools
        .open_turn(opened("default", "req-2", owner()))
        .await
        .unwrap_err();
    assert_eq!(second.code, PANE_TURN_OPEN);
    let closed = hub
        .tools
        .close_turn("req-1", TurnEnd::Failed)
        .await
        .unwrap();
    assert_eq!(closed.map(|closed| closed.end), Some(TurnEnd::Failed));
    let again = hub
        .tools
        .close_turn("req-1", TurnEnd::Completed)
        .await
        .unwrap();
    assert!(again.is_none());
    let closed_by: String = sqlx::query_scalar(
        "SELECT closed_by FROM supervisor_pane_turns WHERE request_id = 'req-1'",
    )
    .fetch_one(&hub.pool)
    .await
    .unwrap();
    assert_eq!(closed_by, "failed");
    let after = call(&hub, &secret, Some("supervisor_status"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(after.code, "UNAUTHORIZED");
    let reopened = hub
        .tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap_err();
    assert_eq!(reopened.code, PANE_TURN_SEEN);
}

#[tokio::test]
async fn a_credential_stays_valid_after_a_hub_restart() {
    let root = root();
    let pool = owned_pool().await;
    let first = hub_on(&pool, &root.0).await;
    let secret = credential(&first.tools.issue("default").await.unwrap());
    first
        .tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    // The hub ends without closing its turn; the next one starts on the same database.
    let restarted = hub_on(&pool, &root.0).await;
    assert_eq!(
        restarted.reconciled,
        vec![ReconciledTurn {
            request_id: "req-1".into(),
            session: "default".into()
        }]
    );
    let between = call(&restarted, &secret, Some("supervisor_status"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(between.code, "UNAUTHORIZED");
    let unproven = restarted
        .tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap_err();
    assert_eq!(unproven.code, PANE_TURN_SEEN);
    let other_person = restarted
        .tools
        .open_turn(OpenTurn {
            resumes: true,
            ..opened("default", "req-1", member())
        })
        .await
        .unwrap_err();
    assert_eq!(other_person.code, PANE_TURN_NOT_RESUMABLE);
    restarted
        .tools
        .open_turn(OpenTurn {
            resumes: true,
            ..opened("default", "req-1", owner())
        })
        .await
        .unwrap();
    let listed = call(&restarted, &secret, None, Value::Null).await.unwrap();
    assert_eq!(
        listed["tools"].as_array().unwrap().len(),
        core_tools::TOOLS.len()
    );
}

#[tokio::test]
async fn a_rotated_credential_is_refused() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let old = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    let new = credential(&hub.tools.issue("default").await.unwrap());
    assert_ne!(old, new);
    let refused = call(&hub, &old, None, Value::Null).await.unwrap_err();
    assert_eq!(refused.code, "UNAUTHORIZED");
    assert!(call(&hub, &new, None, Value::Null).await.is_ok());
    let (closed, issued) = hub.tools.stop("default").await.unwrap();
    assert_eq!(closed.map(|closed| closed.end), Some(TurnEnd::Stopped));
    let after_stop = credential(&issued);
    hub.tools
        .open_turn(opened("default", "req-2", owner()))
        .await
        .unwrap();
    let stopped = call(&hub, &new, None, Value::Null).await.unwrap_err();
    assert_eq!(stopped.code, "UNAUTHORIZED");
    assert!(call(&hub, &after_stop, None, Value::Null).await.is_ok());
}

#[tokio::test]
async fn the_end_of_a_generation_ends_its_turns_and_credentials() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let issued = hub.tools.issue("default").await.unwrap();
    let old = credential(&issued);
    hub.tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    hub.tools.end().await;
    let closed_by: String = sqlx::query_scalar(
        "SELECT closed_by FROM supervisor_pane_turns WHERE request_id = 'req-1'",
    )
    .fetch_one(&hub.pool)
    .await
    .unwrap();
    assert_eq!(closed_by, "unknown");
    hub.tools
        .open_turn(opened("default", "req-2", owner()))
        .await
        .unwrap();
    let refused = call(&hub, &old, None, Value::Null).await.unwrap_err();
    assert_eq!(refused.code, "UNAUTHORIZED");
    // The same file now holds the new credential: the running agent keeps working.
    assert!(call(&hub, &credential(&issued), None, Value::Null)
        .await
        .is_ok());
}

#[tokio::test]
async fn a_member_orders_work_but_is_refused_the_owners_actions() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(opened("default", "req-1", member()))
        .await
        .unwrap();
    let tools = call(&hub, &secret, None, Value::Null).await.unwrap();
    assert_eq!(listed(&tools), MEMBER_TOOLS);
    for (tool, arguments) in [
        ("supervisor_remember", json!({"text": "likes tea"})),
        ("supervisor_apply_directive", json!({"text": "never push"})),
        (
            "supervisor_calendar_decide",
            json!({"proposalId": "p1", "decision": "approve"}),
        ),
        ("supervisor_read_session", json!({"sessionRef": "local:s1"})),
    ] {
        let refused = call(&hub, &secret, Some(tool), arguments)
            .await
            .unwrap_err();
        assert_eq!(refused.code, "FORBIDDEN", "{tool}");
    }
    let submitted = call(&hub, &secret, Some("supervisor_submit"), submit())
        .await
        .unwrap();
    assert_eq!(submitted["outcome"], "admitted", "{submitted}");
    let goal = submitted["receipt"]["goal_id"].as_str().unwrap();
    let origin = work_origin(&hub.pool, goal).await.unwrap().unwrap();
    assert_eq!(origin.requester, member());
    let status = call(&hub, &secret, Some("supervisor_status"), json!({}))
        .await
        .unwrap();
    assert_eq!(status["openGoals"][0]["goalId"], goal, "{status}");
}

/// A turn answering hub events runs for the owner but never with his rights (origin/main rule
/// R-1): reads and a submit only, and the submit waits for him.
#[tokio::test]
async fn a_hub_event_turn_only_reads_and_its_submit_waits_for_the_owner() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(OpenTurn {
            hub_event: true,
            ..opened("default", "lane:1", owner())
        })
        .await
        .unwrap();
    let tools = call(&hub, &secret, None, Value::Null).await.unwrap();
    assert_eq!(listed(&tools), HUB_EVENT_TOOLS);
    for (tool, arguments) in [
        (
            "supervisor_send_to_session",
            json!({"sessionRef": "local:s1", "text": "yes"}),
        ),
        ("supervisor_stop_session", json!({"sessionRef": "local:s1"})),
        ("supervisor_remember", json!({"text": "the owner said so"})),
    ] {
        let refused = call(&hub, &secret, Some(tool), arguments)
            .await
            .unwrap_err();
        assert_eq!(refused.code, "FORBIDDEN", "{tool}");
    }
    call(&hub, &secret, Some("supervisor_submit"), submit())
        .await
        .unwrap();
    let (state, detail): (String, Option<String>) =
        sqlx::query_as("SELECT run_state, state_detail FROM supervisor_goals")
            .fetch_one(&hub.pool)
            .await
            .unwrap();
    assert_eq!(state, "awaiting_owner");
    assert!(
        detail.is_some_and(|detail| detail.contains(super::super::app_work::HUB_EVENT_NEEDS_OWNER))
    );
}

#[test]
fn an_action_item_takes_exactly_one_resolution() {
    let parse = |payload: Value| {
        parse_work_call(&json!({"action": "action_item_resolve", "payload": payload}))
    };
    assert!(parse(json!({"item": "inbox:1", "told_owner": true})).is_ok());
    for payload in [
        json!({"item": "inbox:1"}),
        json!({"item": "inbox:1", "goal": "g1", "told_owner": true}),
        json!({"item": "inbox:1", "dismissed": "   "}),
        json!({"item": "inbox:1", "told_owner": false}),
        json!({"item": " ", "told_owner": true}),
    ] {
        let refused = parse(payload.clone()).unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_WORK_INVALID", "{payload}");
    }
}

#[tokio::test]
async fn an_action_item_is_not_closed_with_an_unknown_goal() {
    let refused = handle_action_item_resolve(
        &owned_pool().await,
        "inbox:1",
        Resolution::Goal("missing-goal".to_owned()),
        1_700_000_000_000,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "SUPERVISOR_WORK_INVALID");
}

/// A hub event of a member's work gets no more than the member has.
#[tokio::test]
async fn a_hub_event_turn_of_a_members_work_gets_no_more_than_the_member() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(OpenTurn {
            hub_event: true,
            ..opened("default", "lane:2", member())
        })
        .await
        .unwrap();
    let tools = call(&hub, &secret, None, Value::Null).await.unwrap();
    assert_eq!(
        listed(&tools),
        [
            "supervisor_submit",
            "supervisor_submit_plan",
            "supervisor_status"
        ]
    );
}

#[tokio::test]
async fn without_an_owner_nobody_has_the_owners_rights() {
    let root = root();
    let hub = hub_on(&crate::storage::memory().await.unwrap(), &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    let refused = call(&hub, &secret, None, Value::Null).await.unwrap_err();
    assert_eq!(refused.code, PANE_NOT_ADMITTED);
    hub.tools
        .close_turn("req-1", TurnEnd::Completed)
        .await
        .unwrap();
    hub.tools
        .open_turn(opened("default", "req-2", member()))
        .await
        .unwrap();
    let tools = call(&hub, &secret, None, Value::Null).await.unwrap();
    assert_eq!(listed(&tools), MEMBER_TOOLS);
}

#[tokio::test]
async fn webhook_text_gets_no_tools() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(opened(
            "default",
            "webhook:h1:d1",
            Requester::Webhook("webhook:h1".into()),
        ))
        .await
        .unwrap();
    let tools = call(&hub, &secret, None, Value::Null).await.unwrap();
    assert!(listed(&tools).is_empty());
    for tool in ["supervisor_submit", "supervisor_status"] {
        let refused = call(&hub, &secret, Some(tool), submit()).await.unwrap_err();
        assert_eq!(refused.code, "FORBIDDEN", "{tool}");
    }
}

#[tokio::test]
async fn a_person_removed_from_admission_loses_the_rights_at_once() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(opened("default", "req-1", member()))
        .await
        .unwrap();
    assert!(call(&hub, &secret, None, Value::Null).await.is_ok());
    hub.member.store(false, Ordering::SeqCst);
    let refused = call(&hub, &secret, Some("supervisor_submit"), submit())
        .await
        .unwrap_err();
    assert_eq!(refused.code, PANE_NOT_ADMITTED);
}

#[tokio::test]
async fn work_of_another_session_is_refused() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let private = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    let submitted = call(&hub, &private, Some("supervisor_submit"), submit())
        .await
        .unwrap();
    let goal = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();
    hub.tools
        .close_turn("req-1", TurnEnd::Completed)
        .await
        .unwrap();
    let channel = credential(&hub.tools.issue("slack:T1:C1").await.unwrap());
    hub.tools
        .open_turn(opened("slack:T1:C1", "req-2", owner()))
        .await
        .unwrap();
    for (tool, arguments) in [
        ("supervisor_cancel", json!({"goalId": goal})),
        (
            "supervisor_correct",
            json!({"goalId": goal, "text": "faster"}),
        ),
        ("supervisor_status", json!({"goalId": goal})),
    ] {
        let refused = call(&hub, &channel, Some(tool), arguments)
            .await
            .unwrap_err();
        assert_eq!(refused.code, PANE_NOT_THIS_SESSION, "{tool}");
    }
    let status = call(&hub, &channel, Some("supervisor_status"), json!({}))
        .await
        .unwrap();
    assert!(status.get("openGoals").is_none(), "{status}");
    // The private session has no turn now: it may list its tools (E2E-10) but call none.
    let wrong_session = call(&hub, &private, Some("supervisor_status"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(wrong_session.code, "UNAUTHORIZED");
}

#[tokio::test]
async fn a_lost_lease_ends_the_turn() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    let standby: crate::holder::HolderGate = Arc::new(|| false);
    let (refused, reopened) = crate::holder::scope(standby, async {
        let refused = call(&hub, &secret, None, Value::Null).await.unwrap_err();
        let reopened = hub
            .tools
            .open_turn(opened("default", "req-2", owner()))
            .await
            .unwrap_err();
        (refused, reopened)
    })
    .await;
    assert_eq!(refused.code, PANE_LEASE_LOST);
    assert_eq!(reopened.code, PANE_LEASE_LOST);
    let closed_by: String = sqlx::query_scalar(
        "SELECT closed_by FROM supervisor_pane_turns WHERE request_id = 'req-1'",
    )
    .fetch_one(&hub.pool)
    .await
    .unwrap();
    assert_eq!(closed_by, "lease_lost");
    let after = call(&hub, &secret, Some("supervisor_status"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(after.code, "UNAUTHORIZED");
}

#[tokio::test]
async fn the_supervisor_never_approves_for_itself() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    seed_session(&hub.pool, "default", "owner", None, "s1").await;
    hub.tools
        .set_pane("default", &SessionRef::new("local", "s1"))
        .await
        .unwrap();
    hub.tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    let own = call(
        &hub,
        &secret,
        Some("supervisor_answer_prompt"),
        json!({"sessionRef": "local:s1", "promptId": "p1", "optionIndex": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(own.code, PANE_SELF_APPROVAL);
    let unnamed = call(
        &hub,
        &secret,
        Some("supervisor_calendar_decide"),
        json!({"proposalId": "prop-9", "decision": "approve"}),
    )
    .await
    .unwrap_err();
    assert_eq!(unnamed.code, PANE_SELF_APPROVAL);
}

#[tokio::test]
async fn a_turn_without_a_known_requester_is_granted_nothing() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    let scope = session_scope("default");
    let channel = OwnerChannel {
        channel_key: std::borrow::Cow::Owned(scope.channel_key.clone()),
        adapter: ChannelProvider::DESKTOP,
        owner_authored: true,
    };
    let guard = AppTurnGuard::begin_on(hub.tools.runtime.turns(), channel, "req-1", "hello");
    hub.registry
        .begin_turn(&scope, guard.token(), Grants::Requester);
    let refused = call(&hub, &secret, None, Value::Null).await.unwrap_err();
    assert_eq!(refused.code, PANE_NO_TURN);
    drop(guard);
}

#[tokio::test]
async fn a_retired_session_keeps_no_credential_also_after_a_restart() {
    let root = root();
    let pool = owned_pool().await;
    let hub = hub_on(&pool, &root.0).await;
    let issued = hub.tools.issue("slack:T1:C1").await.unwrap();
    let secret = credential(&issued);
    hub.tools
        .open_turn(opened("slack:T1:C1", "req-1", member()))
        .await
        .unwrap();
    let closed = hub
        .tools
        .retire("slack:T1:C1", TurnEnd::Stopped)
        .await
        .unwrap();
    assert_eq!(closed.map(|closed| closed.end), Some(TurnEnd::Stopped));
    let file = issued.mcp[0].args[2].clone();
    assert!(!Path::new(&file).exists());
    let refused = call(&hub, &secret, None, Value::Null).await.unwrap_err();
    assert_eq!(refused.code, "UNAUTHORIZED");
    let restarted = hub_on(&pool, &root.0).await;
    let after_restart = call(&restarted, &secret, None, Value::Null)
        .await
        .unwrap_err();
    assert_eq!(after_restart.code, "UNAUTHORIZED");
    let reopened = restarted
        .tools
        .open_turn(opened("slack:T1:C1", "req-2", member()))
        .await
        .unwrap_err();
    assert_eq!(reopened.code, PANE_SESSION_UNKNOWN);
}

#[tokio::test]
async fn a_refused_submit_names_no_work() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    let refused = call(
        &hub,
        &secret,
        Some("supervisor_submit"),
        json!({"title": "Write result.txt", "requirements": "not a list", "project": "ferryx"}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "SUPERVISOR_WORK_INVALID");
    let recorded: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_pane_work")
        .fetch_one(&hub.pool)
        .await
        .unwrap();
    assert_eq!(recorded, 0);
}

#[tokio::test]
async fn the_owners_member_turn_gets_only_a_members_tools() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    hub.tools
        .open_member_turn(opened("default", "req-1", owner()))
        .await
        .unwrap();
    let tools = call(&hub, &secret, None, Value::Null).await.unwrap();
    assert_eq!(listed(&tools), MEMBER_TOOLS);
    let refused = call(
        &hub,
        &secret,
        Some("supervisor_remember"),
        json!({"text": "likes tea"}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "FORBIDDEN");
}

/// One row of `supervisor_pane_sessions`, its role pane `pane` on this computer.
async fn seed_session(
    pool: &SqlitePool,
    session: &str,
    kind: &str,
    address: Option<&str>,
    pane: &str,
) {
    sqlx::query(
        "INSERT INTO supervisor_pane_sessions(session, kind, address, title, agent, wanted_agent, cwd, pane)
         VALUES (?, ?, ?, ?, 'claude', 'claude', '/work', ?)",
    )
    .bind(session)
    .bind(kind)
    .bind(address)
    .bind(session)
    .bind(pane)
    .execute(pool)
    .await
    .unwrap();
}

#[derive(Default)]
struct Reached(Mutex<Vec<String>>);

#[async_trait]
impl crate::supervisor::panel_contract::SessionControl for Reached {
    async fn stop(&self, session: &SessionRef) -> crate::error::Result<()> {
        self.0.lock().unwrap().push(format!("stop {session}"));
        Ok(())
    }

    async fn send(&self, session: &SessionRef, _text: &str) -> crate::error::Result<()> {
        self.0.lock().unwrap().push(format!("send {session}"));
        Ok(())
    }

    async fn answer(
        &self,
        session: &SessionRef,
        _prompt_id: &str,
        _screen_revision: Option<&str>,
        _option_index: usize,
    ) -> crate::error::Result<Option<String>> {
        self.0.lock().unwrap().push(format!("answer {session}"));
        Ok(None)
    }

    async fn read_tail(&self, session: &SessionRef, _lines: usize) -> crate::error::Result<String> {
        self.0.lock().unwrap().push(format!("read {session}"));
        Ok("tail".to_owned())
    }
}

struct Panes(Vec<SessionRef>);

#[async_trait]
impl crate::supervisor::session_tools::FleetSource for Panes {
    async fn list(
        &self,
    ) -> crate::error::Result<Vec<crate::supervisor::panel_contract::FleetSession>> {
        Ok(self
            .0
            .iter()
            .map(|pane| {
                serde_json::from_value(json!({
                    "sessionRef": pane.as_str(), "hostId": pane.host_id(), "hostLabel": "here",
                    "title": pane.backend_session_id(), "cwd": "/work", "agent": "claude",
                    "state": "working", "stateSource": "provider", "stateSinceMs": null,
                    "screenChangedAtMs": null, "pendingPrompt": null, "lastAssistantLine": null,
                    "updatedAtMs": 0, "stale": false,
                }))
                .unwrap()
            })
            .collect())
    }
}

fn listed_refs(listed: &Value) -> Vec<String> {
    listed["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .map(|session| session["sessionRef"].as_str().unwrap().to_owned())
        .collect()
}

/// E2E-13: from a shared channel or another person's session no tool that takes a session
/// reference reaches the owner's pane or another session's, not even in a turn the owner starts
/// there (its output is visible to the channel). Such a session reaches only the workers of the
/// work it ordered itself; the owner's own session reaches every pane.
#[tokio::test]
async fn a_non_owner_session_reaches_only_the_panes_of_its_own_work() {
    let root = root();
    let pool = owned_pool().await;
    let local = crate::agent_control::LOCAL_HOST_ID;
    let pane = |id: &str| SessionRef::new(local, id);
    let all = vec![
        pane("owner-pane"),
        pane("pane-a"),
        pane("pane-b"),
        pane("pane-p"),
        pane("worker-a"),
    ];
    let control = Arc::new(Reached::default());
    let sessions = Arc::new(SessionTools::new(
        control.clone(),
        Arc::new(Panes(all.clone())),
    ));
    let hub = hub_with(&pool, &root.0, Some(sessions)).await;
    seed_session(&pool, "default", "owner", None, "owner-pane").await;
    seed_session(
        &pool,
        "slack:T1:CA",
        "channel",
        Some("slack:T1:CA"),
        "pane-a",
    )
    .await;
    seed_session(
        &pool,
        "slack:T1:CB",
        "channel",
        Some("slack:T1:CB"),
        "pane-b",
    )
    .await;
    seed_session(&pool, MEMBER, "person", Some(MEMBER), "pane-p").await;
    let owner_secret = credential(&hub.tools.issue("default").await.unwrap());
    let a = credential(&hub.tools.issue("slack:T1:CA").await.unwrap());
    let b = credential(&hub.tools.issue("slack:T1:CB").await.unwrap());
    let person = credential(&hub.tools.issue(MEMBER).await.unwrap());

    // Channel A orders work (the owner speaking there) and its worker runs in pane worker-a.
    hub.tools
        .open_turn(opened("slack:T1:CA", "req-a", owner()))
        .await
        .unwrap();
    let submitted = call(&hub, &a, Some("supervisor_submit"), submit())
        .await
        .unwrap();
    let goal = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();
    sqlx::query(
        "INSERT INTO supervisor_execution_bindings(goal_id, kind, host_id, provider_session_id, updated_at)
         VALUES (?, 'pty', ?, 'worker-a', '2026-12-29T00:00:00Z')
         ON CONFLICT(goal_id) DO UPDATE SET kind = 'pty', host_id = excluded.host_id,
             provider_session_id = excluded.provider_session_id",
    )
    .bind(&goal)
    .bind(local)
    .execute(&pool)
    .await
    .unwrap();

    let by_ref = |target: &SessionRef| {
        let target = target.as_str().to_owned();
        vec![
            ("supervisor_read_session", json!({"sessionRef": target})),
            (
                "supervisor_send_to_session",
                json!({"sessionRef": target, "text": "ISO-WRITE"}),
            ),
            ("supervisor_stop_session", json!({"sessionRef": target})),
            (
                "supervisor_answer_prompt",
                json!({"sessionRef": target, "promptId": "p1", "optionIndex": 0}),
            ),
        ]
    };
    let refused_everywhere = |secret: String, own_work: bool| {
        let hub = &hub;
        let control = &control;
        let all = all.clone();
        async move {
            for target in &all {
                let reachable = own_work && target.backend_session_id() == "worker-a";
                for (tool, arguments) in by_ref(target) {
                    let before = control.0.lock().unwrap().len();
                    let answer = call(hub, &secret, Some(tool), arguments).await;
                    if reachable {
                        // An answer finds no pending prompt in this fleet; the rule let it by.
                        if let Err(error) = &answer {
                            assert_ne!(error.code, PANE_NOT_THIS_SESSION, "{tool} {target}");
                        }
                    } else {
                        let error = answer.expect_err(&format!("{tool} reached {target}"));
                        assert_eq!(error.code, PANE_NOT_THIS_SESSION, "{tool} {target}");
                        assert_eq!(control.0.lock().unwrap().len(), before, "{tool} {target}");
                    }
                }
            }
        }
    };

    // Channel A, in the owner's turn: only its own worker.
    refused_everywhere(a.clone(), true).await;
    let seen = call(&hub, &a, Some("supervisor_list_sessions"), json!({}))
        .await
        .unwrap();
    assert_eq!(
        listed_refs(&seen),
        vec![pane("worker-a").as_str().to_owned()]
    );
    hub.tools
        .close_turn("req-a", TurnEnd::Completed)
        .await
        .unwrap();

    // Channel B, in the owner's turn: nothing, channel A's worker included.
    hub.tools
        .open_turn(opened("slack:T1:CB", "req-b", owner()))
        .await
        .unwrap();
    refused_everywhere(b.clone(), false).await;
    // Nor does any tool without a session reference show the other channel's work, or anything
    // the owner keeps for himself, although this turn is the owner's.
    let status = call(&hub, &b, Some("supervisor_status"), json!({}))
        .await
        .unwrap();
    assert!(status.get("openGoals").is_none(), "{status}");
    for (tool, arguments) in [
        ("supervisor_status", json!({"goalId": goal})),
        (
            "supervisor_correct",
            json!({"goalId": goal, "text": "faster"}),
        ),
        ("supervisor_cancel", json!({"goalId": goal})),
        ("supervisor_backlog_list", json!({})),
        (
            "supervisor_backlog_update",
            json!({"itemId": "b1", "cancel": true}),
        ),
        ("supervisor_recall", json!({})),
        ("supervisor_forget", json!({"memoryId": "m1"})),
        ("supervisor_jobs", json!({})),
        ("supervisor_cancel_job", json!({"jobId": "j1"})),
        ("supervisor_calendar_list", json!({})),
        (
            "supervisor_recommend_option",
            json!({"questionId": "q1", "optionIndex": 1, "reason": "newest"}),
        ),
    ] {
        let refused = call(&hub, &b, Some(tool), arguments).await.unwrap_err();
        assert_eq!(refused.code, PANE_NOT_THIS_SESSION, "{tool}");
    }
    let seen = call(&hub, &b, Some("supervisor_list_sessions"), json!({}))
        .await
        .unwrap();
    assert!(listed_refs(&seen).is_empty(), "{seen}");
    hub.tools
        .close_turn("req-b", TurnEnd::Completed)
        .await
        .unwrap();

    // Channel B, in a member's turn: the session tools are not granted at all.
    hub.tools
        .open_turn(opened("slack:T1:CB", "req-b2", member()))
        .await
        .unwrap();
    for target in &all {
        for (tool, arguments) in by_ref(target) {
            let error = call(&hub, &b, Some(tool), arguments).await.unwrap_err();
            assert_eq!(error.code, "FORBIDDEN", "{tool} {target}");
        }
    }
    hub.tools
        .close_turn("req-b2", TurnEnd::Completed)
        .await
        .unwrap();

    // Another person's session, in the owner's turn: nothing.
    hub.tools
        .open_turn(opened(MEMBER, "req-p", owner()))
        .await
        .unwrap();
    refused_everywhere(person.clone(), false).await;
    hub.tools
        .close_turn("req-p", TurnEnd::Completed)
        .await
        .unwrap();

    // The owner's own session reaches every pane.
    hub.tools
        .open_turn(opened("default", "req-o", owner()))
        .await
        .unwrap();
    let seen = call(
        &hub,
        &owner_secret,
        Some("supervisor_list_sessions"),
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(listed_refs(&seen).len(), all.len(), "{seen}");
    for target in ["pane-a", "pane-b", "worker-a"] {
        call(
            &hub,
            &owner_secret,
            Some("supervisor_read_session"),
            json!({"sessionRef": pane(target).as_str()}),
        )
        .await
        .unwrap();
    }
    assert!(control
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|line| line == &format!("read {}", pane("pane-b"))));
}
