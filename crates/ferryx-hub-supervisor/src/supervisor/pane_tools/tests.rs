use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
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
    let runtime = SupervisorRuntime::new();
    let registry: &'static Registry = Box::leak(Box::default());
    let mut router = WorkToolRouter::default();
    router.register(
        WorkScopeKind::PaneSession,
        Arc::new(PaneWorkTools::new(pool.clone(), Arc::clone(&runtime))),
    );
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
    assert!(issued.env.is_empty());
    assert!(issued.mcp[0].env.is_empty());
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

#[tokio::test]
async fn a_call_between_turns_is_refused_and_a_turn_closes_once() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
    let before = call(&hub, &secret, None, Value::Null).await.unwrap_err();
    assert_eq!(before.code, "UNAUTHORIZED");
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
    let after = call(&hub, &secret, None, Value::Null).await.unwrap_err();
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
    let between = call(&restarted, &secret, None, Value::Null)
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
    let wrong_session = call(&hub, &private, None, Value::Null).await.unwrap_err();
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
    let after = call(&hub, &secret, None, Value::Null).await.unwrap_err();
    assert_eq!(after.code, "UNAUTHORIZED");
}

#[tokio::test]
async fn the_supervisor_never_approves_for_itself() {
    let root = root();
    let hub = hub_on(&owned_pool().await, &root.0).await;
    let secret = credential(&hub.tools.issue("default").await.unwrap());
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
