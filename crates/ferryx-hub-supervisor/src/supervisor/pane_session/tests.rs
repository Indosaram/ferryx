use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::supervisor::core_tools::Registry;
use crate::supervisor::ensure_identity;
use crate::supervisor::pane_host::tests::{launcher, FakeHost, TempDir};
use crate::supervisor::pane_host::{PaneHost as _, PanePermission};
use crate::supervisor::pane_tools::PaneWorkTools;
use crate::supervisor::work_router::{WorkScopeKind, WorkToolRouter};

pub(crate) const OWNER: &str = "desktop:owner";
pub(crate) const MEMBER: &str = "slack:T1:UMEMBER";

/// One hub generation's pane sessions over a [`FakeHost`].
pub(crate) struct Rig {
    pub pool: SqlitePool,
    pub host: Arc<FakeHost>,
    pub sessions: Arc<PaneSessions>,
    pub member: Arc<AtomicBool>,
    _dir: TempDir,
    _root: TempDir,
}

/// A rig whose installation has the owner [`OWNER`]; `with_owner` false leaves it without one.
pub(crate) async fn rig(with_owner: bool) -> Rig {
    let pool = crate::storage::memory().await.unwrap();
    if with_owner {
        ensure_identity(&pool, OWNER).await.unwrap();
    }
    rig_on(pool).await
}

pub(crate) async fn rig_on(pool: SqlitePool) -> Rig {
    let dir = TempDir::new("pane-session");
    let root = TempDir::new("pane-session-tools");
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
    let tools = PaneTools::new(pool.clone(), Arc::clone(&runtime), registry, root.0.clone())
        .with_admission(Arc::new(move |principal| {
            principal == MEMBER && admitted.load(Ordering::SeqCst)
        }));
    let (tools, _) = pane_tools::install(tools).await.unwrap();
    let host = Arc::new(FakeHost::default());
    let launcher = Arc::new(launcher(&pool, &dir, Arc::clone(&host)));
    let sessions = Arc::new(PaneSessions::new(
        pool.clone(),
        runtime,
        launcher,
        tools,
        dir.0.clone(),
        "desktop:owner:default".to_owned(),
    ));
    Rig {
        pool,
        host,
        sessions,
        member,
        _dir: dir,
        _root: root,
    }
}

pub(crate) fn new_session(session: &str, kind: SessionKind) -> NewSession {
    NewSession {
        session: session.to_owned(),
        kind,
        address: (kind != SessionKind::Owner).then(|| format!("address:{session}")),
        title: session.to_owned(),
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        choice: SessionChoice::agent(DEFAULT_AGENT),
    }
}

fn wanted() -> Demand {
    Demand {
        idle: true,
        fresh_process: false,
        start: false,
    }
}

#[tokio::test]
async fn two_concurrent_ensures_start_one_pane() {
    let rig = rig(true).await;
    rig.sessions
        .open(new_session("default", SessionKind::Owner))
        .await
        .unwrap();

    let (first, second) = tokio::join!(
        rig.sessions.ensure("default", wanted()),
        rig.sessions.ensure("default", wanted())
    );

    assert_eq!(first.unwrap().pane, second.unwrap().pane);
    assert_eq!(rig.host.state().launches.len(), 1);
}

#[tokio::test]
async fn a_failed_resume_starts_a_seeded_conversation() {
    let rig = rig(true).await;
    rig.sessions
        .open(new_session("default", SessionKind::Owner))
        .await
        .unwrap();
    let first = rig.sessions.ensure("default", wanted()).await.unwrap();
    assert!(first.conversation.is_some());
    rig.host.state().failing_resumes = true;
    rig.host.close(&first.pane).await.unwrap();

    let again = rig.sessions.ensure("default", wanted()).await.unwrap();

    assert_ne!(again.pane, first.pane);
    let launches = rig.host.state().launches.clone();
    let last = launches.last().unwrap();
    assert!(last.resume.is_none(), "the fallback starts a new conversation");
    assert!(last.prompt.is_some(), "and seeds it");
}

#[tokio::test]
async fn a_stopped_session_stays_stopped_until_the_owner_starts_it() {
    let rig = rig(true).await;
    rig.sessions
        .open(new_session("default", SessionKind::Owner))
        .await
        .unwrap();
    let live = rig.sessions.ensure("default", wanted()).await.unwrap();

    rig.sessions.stop("default").await.unwrap();

    assert!(rig.host.state().closed.contains(&live.pane));
    let refused = rig.sessions.ensure("default", wanted()).await.unwrap_err();
    assert_eq!(refused.code, SESSION_STOPPED);
    let started = rig
        .sessions
        .ensure(
            "default",
            Demand {
                start: true,
                ..wanted()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        rig.sessions.load("default").await.unwrap().state,
        SessionState::Live
    );
    assert_ne!(started.pane, live.pane);
}

#[tokio::test]
async fn a_webhook_session_runs_read_only_without_tools_and_never_resumes() {
    let rig = rig(true).await;
    rig.sessions
        .open(new_session("webhook:ci", SessionKind::Webhook))
        .await
        .unwrap();
    let first = rig.sessions.ensure("webhook:ci", wanted()).await.unwrap();
    rig.host.close(&first.pane).await.unwrap();

    rig.sessions.ensure("webhook:ci", wanted()).await.unwrap();

    let launches = rig.host.state().launches.clone();
    for launch in &launches {
        assert_eq!(launch.permission, Some(PanePermission::ReadOnly));
        assert!(launch.mcp_servers.is_empty(), "webhook text gets no tools");
        assert!(launch.resume.is_none(), "a webhook session is never resumed");
        assert!(!launch.vault);
    }
}

#[tokio::test]
async fn a_webhook_session_is_refused_for_an_agent_without_a_read_only_launch() {
    let rig = rig(true).await;
    rig.host
        .state()
        .no_read_only
        .insert(DEFAULT_AGENT.to_owned());
    rig.sessions
        .open(new_session("webhook:ci", SessionKind::Webhook))
        .await
        .unwrap();

    let refused = rig
        .sessions
        .ensure("webhook:ci", wanted())
        .await
        .unwrap_err();

    assert_eq!(refused.code, crate::supervisor::pane_host::AGENT_UNSUPPORTED);
    assert!(rig.host.state().launches.is_empty());
    let row = rig.sessions.load("webhook:ci").await.unwrap();
    assert_eq!(row.state, SessionState::Refused);
    assert!(row.last_error.is_some(), "the refusal keeps its reason");
}

#[tokio::test]
async fn the_supervisors_own_panes_are_known_for_the_prompt_judge_to_skip() {
    let rig = rig(true).await;
    rig.sessions
        .open(new_session("webhook:ci", SessionKind::Webhook))
        .await
        .unwrap();
    let live = rig.sessions.ensure("webhook:ci", wanted()).await.unwrap();

    let own = SessionRef::new(LOCAL_HOST_ID, &live.pane);
    let other = SessionRef::new(LOCAL_HOST_ID, "someone-elses-pane");
    assert!(is_supervisor_pane(&rig.pool, &own).await.unwrap());
    assert!(!is_supervisor_pane(&rig.pool, &other).await.unwrap());
}
