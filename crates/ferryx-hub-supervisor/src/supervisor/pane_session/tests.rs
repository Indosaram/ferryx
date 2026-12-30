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
    let tools = PaneTools::new(pool.clone(), Arc::clone(&runtime), registry, root.0.clone())
        .with_admission(Arc::new(move |principal| principal == MEMBER));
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
        stop: false,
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

/// One settled exchange of `session`: something a new conversation carries over.
async fn settled_exchange(pool: &SqlitePool, session: &str) {
    sqlx::query(
        "INSERT INTO supervisor_messages
            (request_id, session, sender_kind, sender, origin_json, origin_address, text, state,
             result_json, post_state, seq)
         VALUES ('earlier', ?, 'owner', 'desktop:owner', '{}', 'desktop', 'look at the build',
                 'finished', '{\"text\":\"it is green\"}', 'posted',
                 (SELECT COALESCE(MAX(seq), 0) + 1 FROM supervisor_messages))",
    )
    .bind(session)
    .execute(pool)
    .await
    .unwrap();
}

/// A new install has nothing to carry: its first conversation starts with the owner's message,
/// not with a turn about a session that "ran before".
#[tokio::test]
async fn a_first_conversation_with_nothing_to_carry_is_not_seeded() {
    let rig = rig(true).await;
    rig.sessions
        .open(new_session("default", SessionKind::Owner))
        .await
        .unwrap();
    rig.sessions.ensure("default", wanted()).await.unwrap();

    let launches = rig.host.state().launches.clone();
    assert_eq!(launches.len(), 1);
    assert!(launches[0].prompt.is_none(), "{:?}", launches[0].prompt);
}

#[tokio::test]
async fn a_failed_resume_starts_a_seeded_conversation() {
    let rig = rig(true).await;
    rig.sessions
        .open(new_session("default", SessionKind::Owner))
        .await
        .unwrap();
    settled_exchange(&rig.pool, "default").await;
    rig.sessions.ensure("default", wanted()).await.unwrap();
    // A new conversation is known once its pane was read.
    let first = rig.sessions.ensure("default", wanted()).await.unwrap();
    assert!(first.conversation.is_some());
    rig.host.state().failing_resumes = true;
    rig.host.close(&first.pane, PaneClose::Done).await.unwrap();

    let again = rig.sessions.ensure("default", wanted()).await.unwrap();

    assert_ne!(again.pane, first.pane);
    let launches = rig.host.state().launches.clone();
    let last = launches.last().unwrap();
    assert!(
        last.resume.is_none(),
        "the fallback starts a new conversation"
    );
    // It knows what the session knew from its instructions; nothing is typed as a turn.
    assert!(last.prompt.is_none(), "{:?}", last.prompt);
    let file = last.instructions_file.as_ref().expect("its instructions");
    let seed = std::fs::read_to_string(file).expect("and seeds them");
    assert!(seed.contains("look at the build"), "{seed}");
    assert!(seed.contains("[supervisor] it is green"), "{seed}");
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
    rig.host.close(&first.pane, PaneClose::Done).await.unwrap();

    rig.sessions.ensure("webhook:ci", wanted()).await.unwrap();

    let launches = rig.host.state().launches.clone();
    for launch in &launches {
        assert_eq!(launch.permission, Some(PanePermission::ReadOnly));
        assert!(launch.mcp_servers.is_empty(), "webhook text gets no tools");
        assert!(
            launch.resume.is_none(),
            "a webhook session is never resumed"
        );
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

    assert_eq!(
        refused.code,
        crate::supervisor::pane_host::AGENT_UNSUPPORTED
    );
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

/// P12: the persona and model the owner set for a channel's bot reach that channel's pane: the
/// persona in the session's launch instructions, the model at launch. Another channel keeps the
/// plain instructions and the default model.
#[tokio::test]
async fn a_channels_persona_and_route_model_reach_its_pane() {
    let rig = rig(true).await;
    let persona = crate::supervisor::channel_profile::ChannelProfile {
        persona: Some("You are Wawa, the release desk's terse helper.".into()),
        model: Some("route-model-1".into()),
    };
    crate::supervisor::channel_profile::remember(&rig.pool, "address:slack:desk", &persona)
        .await
        .unwrap();
    for session in ["slack:desk", "slack:other"] {
        rig.sessions
            .open(new_session(session, SessionKind::Channel))
            .await
            .unwrap();
        rig.sessions.ensure(session, wanted()).await.unwrap();
    }

    let launches = rig.host.state().launches.clone();
    let read = |index: usize| {
        std::fs::read_to_string(launches[index].instructions_file.as_ref().unwrap()).unwrap()
    };
    assert_eq!(launches[0].model.as_deref(), Some("route-model-1"));
    assert!(read(0).contains("Wawa, the release desk"), "{}", read(0));
    assert!(
        read(0).contains("[ferryx-turn-rules"),
        "the channel rules stay first"
    );
    assert_eq!(launches[1].model, None);
    assert!(!read(1).contains("Wawa"));
}

/// P13: a harness the owner registered runs as its pane agent with its default model; one that
/// runs the owner's own command is refused by name when chosen, and the choice is not stored.
#[tokio::test]
async fn a_registered_harness_is_launched_and_a_custom_command_is_refused_by_name() {
    let rig = rig(true).await;
    for (id, kind, command, model) in [
        ("my-maho", "mhc", "maho", Some("registered-model")),
        ("my-script", "custom", "/opt/bin/agent.sh", None),
    ] {
        sqlx::query(
            "INSERT INTO supervisor_harnesses
                (id, name, kind, command, args_json, default_model, byok_env_var, enabled, created_at, updated_at)
             VALUES (?, ?, ?, ?, '[]', ?, NULL, 1, '2026-12-29T00:00:00Z', '2026-12-29T00:00:00Z')",
        )
        .bind(id)
        .bind(format!("{id} harness"))
        .bind(kind)
        .bind(command)
        .bind(model)
        .execute(&rig.pool)
        .await
        .unwrap();
    }
    rig.sessions
        .open(new_session("default", SessionKind::Owner))
        .await
        .unwrap();

    let refused = rig
        .sessions
        .choose("default", &SessionChoice::agent("my-script"))
        .await
        .unwrap_err();
    assert_eq!(
        refused.code,
        crate::supervisor::registered_harness::HARNESS_REFUSED
    );
    assert!(
        refused.message.contains("my-script harness"),
        "{}",
        refused.message
    );
    assert!(
        refused.message.contains("/opt/bin/agent.sh"),
        "{}",
        refused.message
    );
    assert_eq!(
        rig.sessions.load("default").await.unwrap().wanted.agent,
        DEFAULT_AGENT
    );

    rig.sessions
        .choose("default", &SessionChoice::agent("my-maho"))
        .await
        .unwrap();
    rig.sessions.ensure("default", wanted()).await.unwrap();
    let launch = rig.host.state().launches.last().cloned().unwrap();
    assert_eq!(
        launch.agent, DEFAULT_AGENT,
        "the registered mhc kind runs as the maho pane agent"
    );
    assert_eq!(launch.model.as_deref(), Some("registered-model"));
}

/// P14: owner sessions carry the owner's memory identity; a channel's and another person's
/// sessions each get a memory of their own that is never the owner's or each other's.
#[tokio::test]
async fn only_owner_sessions_carry_the_owners_memory() {
    let rig = rig(true).await;
    for (session, kind) in [
        ("default", SessionKind::Owner),
        ("slack:desk", SessionKind::Channel),
        ("slack:person", SessionKind::Person),
    ] {
        rig.sessions.open(new_session(session, kind)).await.unwrap();
        rig.sessions.ensure(session, wanted()).await.unwrap();
    }
    let launches = rig.host.state().launches.clone();
    use crate::supervisor::pane_host::AgentMemory;
    assert_eq!(launches[0].memory, AgentMemory::Owner);
    assert!(!launches[0].env.contains_key("MAHO_MEMORY_HOME"));
    let home = |index: usize| {
        launches[index]
            .env
            .get("MAHO_MEMORY_HOME")
            .cloned()
            .unwrap()
    };
    assert!(matches!(launches[1].memory, AgentMemory::Session(_)));
    assert!(matches!(launches[2].memory, AgentMemory::Session(_)));
    assert_ne!(home(1), home(2));
    for index in [1, 2] {
        assert!(home(index).contains("sessions"), "{}", home(index));
        assert_ne!(
            launches[index].cwd, launches[0].cwd,
            "never the owner's memory home"
        );
    }
}

/// LV-1: a dialog the agent opened in its pane before any turn (a first-run question) is told to
/// the owner once, with the pane to answer it in; a phone or messenger owner could not see it.
#[tokio::test]
async fn a_dialog_open_before_any_turn_is_told_to_the_owner_once() {
    let rig = rig(true).await;
    rig.sessions
        .open(new_session("default", SessionKind::Owner))
        .await
        .unwrap();
    let pane = rig.sessions.ensure("default", wanted()).await.unwrap().pane;
    let mut reading = FakeHost::live_reading(None);
    reading.activity = crate::supervisor::pane_host::PaneActivity::Blocked;
    reading.prompt_open = true;
    reading.prompt_id = Some("trust-dialog".to_owned());
    rig.host.set_reading(&pane, Some(reading));

    rig.sessions.ensure("default", wanted()).await.unwrap();
    rig.sessions.ensure("default", wanted()).await.unwrap();

    let told: Vec<String> = sqlx::query_scalar("SELECT text FROM chat_outbox ORDER BY id")
        .fetch_all(&rig.pool)
        .await
        .unwrap();
    let about: Vec<&String> = told.iter().filter(|text| text.contains(&pane)).collect();
    assert_eq!(about.len(), 1, "told once, naming the pane: {told:?}");
}

/// B2-2: a channel session whose agent cannot start without the owner's own MCP servers and
/// extensions is refused with the reason and never launched.
#[tokio::test]
async fn a_channel_session_is_refused_for_an_agent_that_would_load_the_owners_configuration() {
    let rig = rig(true).await;
    rig.host
        .state()
        .not_isolated
        .insert(DEFAULT_AGENT.to_owned());
    rig.sessions
        .open(new_session("channel:C1", SessionKind::Channel))
        .await
        .unwrap();

    let refused = rig
        .sessions
        .ensure("channel:C1", wanted())
        .await
        .unwrap_err();

    assert_eq!(
        refused.code,
        crate::supervisor::pane_host::AGENT_UNSUPPORTED
    );
    assert!(rig.host.state().launches.is_empty());
    let row = rig.sessions.load("channel:C1").await.unwrap();
    assert_eq!(row.state, SessionState::Refused);
    assert!(row.last_error.is_some(), "the refusal keeps its reason");
}

/// R2A-7: a registered harness runs with the owner's own key and arguments, so a channel session
/// that names one is refused with the reason and never launched with them.
#[tokio::test]
async fn a_channel_session_never_runs_the_owners_registered_harness() {
    let rig = rig(true).await;
    sqlx::query(
        "INSERT INTO supervisor_harnesses
            (id, name, kind, command, args_json, default_model, byok_env_var, enabled, created_at, updated_at)
         VALUES ('work-claude', 'Work Claude', 'claude_code', 'claude', '[\"--verbose\"]', NULL, 'FX_OWNER_KEY', 1,
                 '2026-12-29T00:00:00Z', '2026-12-29T00:00:00Z')",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    let mut channel = new_session("channel:C1", SessionKind::Channel);
    channel.choice = SessionChoice::agent("work-claude");
    rig.sessions.open(channel).await.unwrap();

    let refused = rig
        .sessions
        .ensure("channel:C1", wanted())
        .await
        .unwrap_err();

    assert_eq!(
        refused.code,
        crate::supervisor::registered_harness::HARNESS_REFUSED
    );
    assert!(rig.host.state().launches.is_empty());
    let row = rig.sessions.load("channel:C1").await.unwrap();
    assert_eq!(row.state, SessionState::Refused);
}

/// R2A-2: a channel session set up in the folder those sessions once shared works in a private
/// folder of its own, made with owner-only rights, and its row is moved there; the owner session
/// keeps his own folder.
#[tokio::test]
async fn every_channel_session_works_in_a_private_folder_of_its_own() {
    let rig = rig(true).await;
    let shared = rig.sessions.launcher().channel_folder();
    for session in ["channel:C1", "channel:C2"] {
        let mut row = new_session(session, SessionKind::Channel);
        row.cwd = shared.to_string_lossy().into_owned();
        rig.sessions.open(row).await.unwrap();
        rig.sessions.ensure(session, wanted()).await.unwrap();
    }
    let owner_cwd = std::env::temp_dir().to_string_lossy().into_owned();
    rig.sessions
        .open(new_session("default", SessionKind::Owner))
        .await
        .unwrap();
    rig.sessions.ensure("default", wanted()).await.unwrap();

    let first = rig.sessions.load("channel:C1").await.unwrap().cwd;
    let second = rig.sessions.load("channel:C2").await.unwrap().cwd;
    assert_ne!(first, second, "no two sessions share a folder");
    for folder in [&first, &second] {
        let folder = std::path::Path::new(folder);
        assert!(
            folder.starts_with(&shared) && folder != shared,
            "{folder:?}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(folder).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "owner-only rights on {folder:?}");
        }
    }
    let launched: Vec<String> = rig
        .host
        .state()
        .launches
        .iter()
        .map(|launch| launch.cwd.clone())
        .collect();
    assert!(
        launched.contains(&first) && launched.contains(&second),
        "{launched:?}"
    );
    assert_eq!(rig.sessions.load("default").await.unwrap().cwd, owner_cwd);
}

/// M-4: an agent that is not installed answers the message at once (the message fails with what
/// is missing and is to be sent again) instead of waiting for the agent; the session itself is not
/// refused, so the next message starts it once the agent is back. On the old code the error was
/// transient and the message waited with no answer.
#[test]
fn an_agent_that_is_not_installed_fails_the_message_at_once() {
    let missing = SessionError::new(
        crate::supervisor::pane_host::AGENT_NOT_INSTALLED,
        "mhc is not installed on this computer",
    );
    assert!(!missing.is_transient(), "{missing}");
}

#[tokio::test]
async fn a_moved_owner_session_with_cleared_cwd_uses_local_home_and_seeds() {
    let rig = rig(true).await;
    let mut row = new_session("default", SessionKind::Owner);
    row.cwd = String::new();
    rig.sessions.open(row).await.unwrap();
    settled_exchange(&rig.pool, "default").await;
    sqlx::query(
        "UPDATE supervisor_pane_sessions
            SET pane = 'pane-from-source', conversation = NULL, guard = NULL, cwd = '', state = 'live'
          WHERE session = 'default'",
    )
    .execute(&rig.pool)
    .await
    .unwrap();

    let live = rig.sessions.ensure("default", wanted()).await.unwrap();

    assert!(live.started);
    assert_ne!(live.pane, "pane-from-source");
    let launch = rig.host.state().launches.last().unwrap().clone();
    assert!(launch.resume.is_none());
    let expected_home = crate::hub_env::home_dir().expect("home dir");
    assert_eq!(
        rig.sessions.load("default").await.unwrap().cwd,
        expected_home.to_string_lossy()
    );
    let seed = std::fs::read_to_string(launch.instructions_file.expect("seeded file")).unwrap();
    assert!(seed.contains("look at the build"), "{seed}");
}
