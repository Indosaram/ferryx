//! Installation set-up: one identity per installation, idempotent re-runs, and refusals that
//! write nothing instead of rebinding.
use sqlx::SqlitePool;

use crate::supervisor::*;

const OWNER: &str = "qa-owner";
const REPO: &str = "github.com/example/qa-supervisor";
const HOST: &str = "local";
const DIR: &str = "/work/qa-supervisor/.git";

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn rows(pool: &SqlitePool) -> [i64; 3] {
    [
        count(pool, "SELECT COUNT(*) FROM supervisor_identity").await,
        count(pool, "SELECT COUNT(*) FROM supervisor_projects").await,
        count(pool, "SELECT COUNT(*) FROM supervisor_project_hosts").await,
    ]
}

#[tokio::test]
async fn setup_rerun_with_the_same_arguments_returns_the_same_ids() {
    let pool = crate::storage::memory().await.unwrap();
    assert!(identities(&pool).await.unwrap().is_empty());
    let (identity, project, host) = provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR)
        .await
        .unwrap();
    assert_eq!(identity.owner_principal, OWNER);
    assert_eq!(identity.memory_name, MEMORY_NAME);
    assert_eq!(project.supervisor_id, identity.supervisor_id);
    assert_eq!(host.project_id, project.project_id);
    assert_eq!(host.git_common_dir, DIR);
    assert_eq!(rows(&pool).await, [1, 1, 1]);

    let (again_identity, again_project, again_host) =
        provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR)
            .await
            .unwrap();
    assert_eq!(again_identity, identity);
    assert_eq!(again_project, project);
    assert_eq!(again_host, host, "an unchanged mapping is not rewritten");
    assert_eq!(rows(&pool).await, [1, 1, 1]);
    assert_eq!(identities(&pool).await.unwrap(), vec![identity.clone()]);
    // Admission resolves the set-up project and host without any choice.
    assert_eq!(
        project_for_host(&pool, HOST, DIR).await.unwrap(),
        Some(project)
    );
}

#[tokio::test]
async fn setup_refuses_to_rebind_and_writes_nothing() {
    let pool = crate::storage::memory().await.unwrap();
    let (_, project, _) = provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR)
        .await
        .unwrap();

    let moved = provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, "/elsewhere/.git")
        .await
        .unwrap_err();
    assert_eq!(moved.code(), SETUP_CONFLICT, "{moved}");

    let renamed = provision_owner(&pool, OWNER, "renamed", REPO, HOST, DIR)
        .await
        .unwrap_err();
    assert_eq!(renamed.code(), SETUP_CONFLICT, "{renamed}");

    // The same directory on the same host cannot also be another project's checkout, and the
    // refused project is not left behind.
    let claimed = provision_owner(&pool, OWNER, "other", "github.com/example/other", HOST, DIR)
        .await
        .unwrap_err();
    assert_eq!(claimed.code(), SETUP_CONFLICT, "{claimed}");

    assert_eq!(rows(&pool).await, [1, 1, 1]);
    let dir: String = sqlx::query_scalar(
        "SELECT git_common_dir FROM supervisor_project_hosts WHERE project_id = ?",
    )
    .bind(&project.project_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dir, DIR);
}

#[tokio::test]
async fn setup_reuses_an_existing_identity_and_never_adds_a_second_owner() {
    let pool = crate::storage::memory().await.unwrap();
    let existing = ensure_identity(&pool, OWNER).await.unwrap();

    let (identity, _, _) = provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR)
        .await
        .unwrap();
    assert_eq!(identity, existing, "the installation's identity is reused");

    let stranger = provision_owner(
        &pool,
        "someone-else",
        "theirs",
        "github.com/x/y",
        HOST,
        "/y/.git",
    )
    .await
    .unwrap_err();
    assert_eq!(stranger.code(), SETUP_CONFLICT, "{stranger}");
    assert_eq!(rows(&pool).await, [1, 1, 1]);
    assert!(identity_of(&pool, "someone-else").await.unwrap().is_none());
    // A second project for the same owner is fine: one identity, several projects.
    provision_owner(
        &pool,
        OWNER,
        "second",
        "github.com/example/second",
        HOST,
        "/second/.git",
    )
    .await
    .unwrap();
    assert_eq!(rows(&pool).await, [1, 2, 2]);
}

#[tokio::test]
async fn setup_validates_its_arguments() {
    let pool = crate::storage::memory().await.unwrap();
    for (owner, host, dir) in [
        (" qa-owner", HOST, DIR),
        (OWNER, "", DIR),
        (OWNER, HOST, ""),
    ] {
        let refused = provision_owner(&pool, owner, "qa-supervisor", REPO, host, dir)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), "INVALID_REQUEST", "{refused}");
    }
    assert_eq!(rows(&pool).await, [0, 0, 0]);
}

/// A WAL file database with several connections, so the two provisions really contend for the
/// write lock (BEGIN IMMEDIATE) instead of sharing one in-memory connection.
async fn file_pool() -> (SqlitePool, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("ferryx-hub-setup-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let pool = crate::storage::connect(&dir.join("hub.sqlite"))
        .await
        .unwrap();
    (pool, dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_setups_keep_one_owner_and_one_mapping() {
    let (pool, dir) = file_pool().await;
    let (mine, theirs) = tokio::join!(
        tokio::spawn({
            let pool = pool.clone();
            async move { provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR).await }
        }),
        tokio::spawn({
            let pool = pool.clone();
            async move {
                provision_owner(
                    &pool,
                    "someone-else",
                    "theirs",
                    "github.com/x/y",
                    HOST,
                    "/y/.git",
                )
                .await
            }
        }),
    );
    let (mine, theirs) = (mine.unwrap(), theirs.unwrap());
    assert_eq!(
        usize::from(mine.is_ok()) + usize::from(theirs.is_ok()),
        1,
        "exactly one owner wins: {mine:?} / {theirs:?}"
    );
    let loser = mine.as_ref().err().or(theirs.as_ref().err()).unwrap();
    assert_eq!(loser.code(), SETUP_CONFLICT, "{loser}");
    assert_eq!(rows(&pool).await, [1, 1, 1]);
    pool.close().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;

    let (pool, dir) = file_pool().await;
    let (first, second) = tokio::join!(
        tokio::spawn({
            let pool = pool.clone();
            async move { provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR).await }
        }),
        tokio::spawn({
            let pool = pool.clone();
            async move { provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR).await }
        }),
    );
    let (first, second) = (first.unwrap().unwrap(), second.unwrap().unwrap());
    assert_eq!(first.0, second.0, "one identity");
    assert_eq!(first.1, second.1, "one project");
    assert_eq!(first.2.project_id, second.2.project_id);
    assert_eq!(first.2.git_common_dir, second.2.git_common_dir);
    assert_eq!(rows(&pool).await, [1, 1, 1]);
    pool.close().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn an_identity_alone_is_provisioned_once_and_never_for_a_second_owner() {
    let pool = crate::storage::memory().await.unwrap();
    let identity = provision_identity(&pool, OWNER).await.unwrap();
    assert_eq!(identity.owner_principal, OWNER);
    assert_eq!(identity.memory_name, MEMORY_NAME);
    assert_eq!(rows(&pool).await, [1, 0, 0], "no project is created");
    assert_eq!(provision_identity(&pool, OWNER).await.unwrap(), identity);
    let stranger = provision_identity(&pool, "someone-else").await.unwrap_err();
    assert_eq!(stranger.code(), SETUP_CONFLICT, "{stranger}");
    assert_eq!(
        provision_identity(&pool, " padded")
            .await
            .unwrap_err()
            .code(),
        "INVALID_REQUEST"
    );
    // A later full setup reuses it.
    let (again, _, _) = provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR)
        .await
        .unwrap();
    assert_eq!(again, identity);
    assert_eq!(rows(&pool).await, [1, 1, 1]);
}

#[test]
fn the_default_owner_is_the_slack_owner_else_the_local_account() {
    use crate::supervisor::setup::default_owner_principal;
    assert_eq!(
        default_owner_principal(Some("T1"), Some("U1"), "indo"),
        "slack:T1:U1"
    );
    assert_eq!(
        default_owner_principal(Some("T1"), None, "indo"),
        "local:indo"
    );
    assert_eq!(
        default_owner_principal(Some(" "), Some("U1"), "indo"),
        "local:indo"
    );
    assert_eq!(
        default_owner_principal(None, None, " in\tdo\n"),
        "local:indo"
    );
    assert_eq!(default_owner_principal(None, None, ""), "local:owner");
    let long = "a".repeat(400);
    assert_eq!(
        default_owner_principal(None, None, &long).chars().count(),
        256
    );
}

mod status {
    #[tokio::test]
    async fn the_known_slack_team_is_the_one_stored_slack_workspace() {
        use crate::supervisor::setup::known_slack_team;
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(known_slack_team(&pool).await.unwrap(), None);
        for (key, platform, team) in [("s1", "slack", "T1"), ("s2", "discord", "G1")] {
            sqlx::query(
                "INSERT INTO sessions (session_key, platform, guild_id, channel_id, user_id)
                 VALUES (?, ?, ?, 'C1', 'U1')",
            )
            .bind(key)
            .bind(platform)
            .bind(team)
            .execute(&pool)
            .await
            .unwrap();
        }
        assert_eq!(
            known_slack_team(&pool).await.unwrap().as_deref(),
            Some("T1")
        );
        sqlx::query(
            "INSERT INTO sessions (session_key, platform, guild_id, channel_id, user_id)
             VALUES ('s3', 'slack', 'T2', 'C2', 'U1')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(known_slack_team(&pool).await.unwrap(), None);
    }

    use super::*;
    use crate::meta::mhc_fault::SupervisorFault;
    use crate::meta::mhc_profile::REQUIRED_CAPABILITIES;
    use crate::meta::mhc_supervisor::{HealthState, SupervisorHealth};
    use crate::supervisor::setup::{set_setup_flags, setup_status, EngineView, NextAction};

    fn health(state: HealthState, drop: Option<&str>) -> SupervisorHealth {
        SupervisorHealth {
            state,
            generation: 1,
            pid: None,
            capabilities: REQUIRED_CAPABILITIES
                .iter()
                .filter(|capability| Some(**capability) != drop)
                .map(|capability| (*capability).to_owned())
                .collect(),
            server_version: None,
            fault: None,
            detail: None,
            queued_decisions: 0,
        }
    }

    fn ready() -> EngineView {
        EngineView {
            enabled: true,
            installed: true,
            health: Some(health(HealthState::Ready, None)),
        }
    }

    async fn next(pool: &SqlitePool, engine: EngineView) -> NextAction {
        setup_status(pool, engine).await.unwrap().next_action
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_async_engine_view_reads_off_the_runtime_and_falls_back_to_off() {
        // The reader runs on the blocking pool even on a single-threaded runtime.
        let read = EngineView::read_with(ready).await;
        assert_eq!(read, ready());
        // A reader that cannot finish counts as off; no engine is installed in tests.
        let failed = EngineView::read_with(|| panic!("the hub env file read failed")).await;
        assert_eq!(
            failed,
            EngineView {
                enabled: false,
                installed: false,
                health: None
            }
        );
    }

    #[tokio::test]
    async fn the_engine_steps_come_first_and_name_the_fault() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(
            next(&pool, EngineView::default()).await,
            NextAction::EnableEngine
        );
        let restart = setup_status(
            &pool,
            EngineView {
                enabled: true,
                installed: false,
                health: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(restart.next_action, NextAction::RestartRequired);
        assert!(restart.restart_required);
        assert_eq!(restart.engine_state, "absent");
        let mut waiting = ready();
        waiting.health = Some(health(HealthState::Waiting, None));
        assert_eq!(next(&pool, waiting).await, NextAction::WaitEngine);
        // A lead the hub slept after an idle stretch is a wait, never a fault to fix.
        let mut sleeping = ready();
        sleeping.health = Some(health(HealthState::Sleeping, None));
        let asleep = setup_status(&pool, sleeping).await.unwrap();
        assert_eq!(
            (asleep.engine_state.as_str(), asleep.next_action),
            ("sleeping", NextAction::WaitEngine)
        );
        assert!(
            asleep.engine_fault.is_none(),
            "a hub-chosen sleep is not a fault"
        );
        assert!(asleep.supervisor_healthy);
        let mut never_started = ready();
        never_started.health = Some(SupervisorHealth {
            generation: 0,
            ..health(HealthState::Stopped, None)
        });
        let starting = setup_status(&pool, never_started).await.unwrap();
        assert_eq!(
            (starting.engine_state.as_str(), starting.next_action),
            ("starting", NextAction::WaitEngine)
        );

        let mut short = ready();
        short.health = Some(health(HealthState::Ready, Some("memory_forget")));
        let fix = setup_status(&pool, short).await.unwrap();
        assert_eq!(fix.next_action, NextAction::FixEngine);
        assert_eq!(fix.missing_capabilities, ["memory_forget"]);
        assert_eq!(fix.engine_fault.unwrap().code, "MHC_CAPABILITY_MISSING");
        let mut degraded = ready();
        degraded.health = Some(SupervisorHealth {
            fault: Some(SupervisorFault::missing_executable("mhc")),
            ..health(HealthState::Degraded, None)
        });
        let fault = setup_status(&pool, degraded).await.unwrap();
        assert_eq!(fault.next_action, NextAction::FixEngine);
        assert_eq!(fault.engine_state, "degraded");
        assert_eq!(fault.engine_fault.unwrap().code, "MHC_MISSING_EXECUTABLE");
    }

    #[tokio::test]
    async fn an_upgrade_walks_owner_projects_memory_and_adoption_in_order() {
        let pool = crate::storage::memory().await.unwrap();
        crate::lanes::state::insert_lane(
            &pool,
            "nightly",
            "Nightly",
            "lead",
            "/repo",
            "file marker",
        )
        .await
        .unwrap();
        crate::supervisor::cutover::note_import(&pool)
            .await
            .unwrap();
        assert_eq!(next(&pool, ready()).await, NextAction::CreateOwner);
        provision_identity(&pool, OWNER).await.unwrap();
        assert_eq!(next(&pool, ready()).await, NextAction::MapProjects);
        provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR)
            .await
            .unwrap();
        // No cutover step: the legacy intake is gone, and the startup conversion records it. Until
        // it is recorded the status says the conversion is still running.
        let converting = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(
            (
                converting.intake.legacy.as_str(),
                converting.intake.origin.as_str()
            ),
            ("converting", "upgrade")
        );
        crate::supervisor::cutover::convert_at_startup(&pool, std::time::Duration::from_secs(10))
            .await
            .unwrap();
        let converted = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(converted.next_action, NextAction::Adopt);
        assert_eq!(converted.projects, 1);
        assert_eq!(
            (
                converted.intake.unified_open,
                converted.intake.legacy.as_str(),
                converted.intake.origin.as_str()
            ),
            (true, "stopped", "cutover")
        );
        assert!(
            converted.intake.legacy_history
                && converted.auto_cutover
                && !converted.memory_import.enabled
        );

        set_setup_flags(&pool, Some(true)).await.unwrap();
        let import = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(import.next_action, NextAction::ImportMemory);
        assert!(import.memory_import.enabled);
        assert_eq!(import.adoptable, 1);
        assert_eq!(
            crate::supervisor::setup::adoptable_lane_keys(&pool)
                .await
                .unwrap(),
            vec!["nightly".to_owned()]
        );

        set_setup_flags(&pool, Some(false)).await.unwrap();
        assert_eq!(next(&pool, ready()).await, NextAction::Adopt);
        crate::lanes::state::transition(
            &pool,
            "nightly",
            crate::lanes::state::LaneStatus::Failed,
            Some("given up"),
        )
        .await
        .unwrap();
        let done = setup_status(&pool, ready()).await.unwrap();
        assert_eq!((done.adoptable, done.next_action), (0, NextAction::None));
    }

    /// A fresh hub reads as open with no legacy, and setup never asks for a cutover.
    #[tokio::test]
    async fn a_fresh_hub_reads_the_unified_intake_open_and_never_asks_for_a_cutover() {
        let pool = crate::storage::memory().await.unwrap();
        provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR)
            .await
            .unwrap();
        let fresh = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(
            (
                fresh.intake.unified_open,
                fresh.intake.legacy.as_str(),
                fresh.intake.origin.as_str()
            ),
            (true, "idle", "fresh")
        );
        assert!(!fresh.intake.legacy_history && fresh.auto_cutover);
        assert_eq!(fresh.next_action, NextAction::None);
    }

    #[tokio::test]
    async fn the_status_wire_shape_is_camel_case_with_snake_case_actions() {
        let pool = crate::storage::memory().await.unwrap();
        let value = serde_json::to_value(setup_status(&pool, EngineView::default()).await.unwrap())
            .unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "adoptable",
                "autoCutover",
                "core",
                "engineEnabled",
                "engineFault",
                "engineInstalled",
                "engineState",
                "intake",
                "memoryImport",
                "mhcInstall",
                "mhcModels",
                "missingCapabilities",
                "nextAction",
                "owner",
                "projects",
                "restartRequired",
                "retiredModelKeys",
                "supervisorHealthy",
            ]
        );
        assert!(value["mhcInstall"].is_null());
        assert!(value["mhcModels"].is_null(), "no probe recorded yet");
        assert_eq!(value["nextAction"], "enable_engine");
        assert_eq!(value["engineState"], "absent");
        assert!(value["owner"].is_null() && value["engineFault"].is_null());
        assert_eq!(value["supervisorHealthy"], true);
        assert_eq!(
            value["intake"],
            serde_json::json!({"unifiedOpen": true, "legacy": "idle", "origin": "fresh", "legacyHistory": false})
        );
        let mut memory = value["memoryImport"].clone();
        let daily = memory
            .as_object_mut()
            .unwrap()
            .remove("dailyTokens")
            .unwrap();
        assert_eq!(
            memory,
            serde_json::json!({"enabled": false, "sessions": 0, "turns": 0, "lastAt": null, "lastPass": null})
        );
        let mut daily_keys: Vec<&str> = daily
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        daily_keys.sort_unstable();
        assert_eq!(
            daily_keys,
            ["cap", "day", "inputTokens", "reached", "unknownCalls"]
        );
    }

    #[tokio::test]
    async fn setup_reports_the_models_mhc_resolved_and_names_an_unresolved_one() {
        use crate::model_policy::{record, MhcModels, MHC_MODEL_UNRESOLVED};
        let pool = crate::storage::memory().await.unwrap();
        let models = MhcModels {
            default_model: "hms/deepseek-v4.1-flash-free".into(),
            model_fallback: true,
            fallback_chain: vec!["mahoquot/gemini-4-neon-xhigh".into()],
        };
        record(&pool, &Ok(models.clone())).await.unwrap();
        let status = setup_status(&pool, EngineView::default()).await.unwrap();
        assert_eq!(
            status.mhc_models.and_then(|probe| probe.models),
            Some(models)
        );
        assert!(status.engine_fault.is_none());
        record(&pool, &Err("mhc resolved no default model".into()))
            .await
            .unwrap();
        let status = setup_status(&pool, EngineView::default()).await.unwrap();
        let fault = status.engine_fault.expect("unresolved model fault");
        assert_eq!(
            (fault.code.as_str(), fault.message.as_str()),
            (MHC_MODEL_UNRESOLVED, "mhc resolved no default model")
        );
    }

    #[tokio::test]
    async fn a_failed_runtime_install_is_the_engine_fault_until_one_succeeds() {
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::setup::record_mhc_install(&pool, Some("bad signature"))
            .await
            .unwrap();
        let status = setup_status(&pool, EngineView::default()).await.unwrap();
        let fault = status.mhc_install.clone().expect("install fault");
        assert_eq!(fault.code, crate::supervisor::setup::MHC_INSTALL_FAILED);
        assert!(fault.message.contains("bad signature"), "{}", fault.message);
        assert_eq!(status.engine_fault, Some(fault));
        crate::supervisor::setup::record_mhc_install(&pool, None)
            .await
            .unwrap();
        let status = setup_status(&pool, EngineView::default()).await.unwrap();
        assert_eq!((status.mhc_install, status.engine_fault), (None, None));
    }

    /// One recorded engine turn of this installation, `minutes_ago` minutes old.
    async fn record_call(pool: &SqlitePool, outcome: &str, minutes_ago: i64) {
        let at = (chrono::Utc::now() - chrono::Duration::minutes(minutes_ago)).to_rfc3339();
        sqlx::query(
            "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
             VALUES('qa','decision',12,?,1,?)",
        )
        .bind(outcome)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_ready_engine_that_keeps_failing_its_calls_is_degraded() {
        let pool = crate::storage::memory().await.unwrap();
        let before = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(
            (before.engine_state.as_str(), before.supervisor_healthy),
            ("ready", true)
        );
        assert!(before.engine_fault.is_none());

        // Two of five failing is not more than half: the engine stays healthy.
        for outcome in ["ok", "ok", "ok", "MHC_PROVIDER", "MHC_TIMEOUT"] {
            record_call(&pool, outcome, 1).await;
        }
        let half = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(
            (half.engine_state.as_str(), half.supervisor_healthy),
            ("ready", true)
        );

        // Exactly half failing is still not more than half.
        record_call(&pool, "MHC_PROVIDER", 0).await;
        let half = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(
            (half.engine_state.as_str(), half.supervisor_healthy),
            ("ready", true)
        );

        // Past half, the newest calls make the engine degraded with the dominant code, and the
        // setup order it had is untouched.
        record_call(&pool, "MHC_PROVIDER", 0).await;
        let degraded = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(degraded.engine_state, "degraded");
        assert!(!degraded.supervisor_healthy);
        let fault = degraded.engine_fault.unwrap();
        assert_eq!(fault.code, "MHC_PROVIDER");
        assert!(
            fault.message.contains("4 of the last 7"),
            "{}",
            fault.message
        );
        assert!(fault.message.contains("MHC_PROVIDER"), "{}", fault.message);
        assert_eq!(degraded.next_action, before.next_action);

        // A clean run ends the degradation.
        for _ in 0..8 {
            record_call(&pool, "ok", 0).await;
        }
        let recovered = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(
            (
                recovered.engine_state.as_str(),
                recovered.supervisor_healthy
            ),
            ("ready", true)
        );
        assert!(recovered.engine_fault.is_none());
    }

    #[tokio::test]
    async fn only_the_last_thirty_minutes_and_twenty_calls_count() {
        let pool = crate::storage::memory().await.unwrap();
        // Failures older than the window say nothing about the engine now.
        for _ in 0..5 {
            record_call(&pool, "MHC_PROVIDER", 31).await;
        }
        let old = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(old.engine_state, "ready");
        assert!(old.supervisor_healthy);

        // The window keeps the newest twenty: failures that fell out of it do not count.
        for _ in 0..5 {
            record_call(&pool, "MHC_PROVIDER", 10).await;
        }
        for _ in 0..20 {
            record_call(&pool, "ok", 1).await;
        }
        let windowed = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(
            (windowed.engine_state.as_str(), windowed.supervisor_healthy),
            ("ready", true)
        );
        assert!(windowed.engine_fault.is_none());
    }

    #[tokio::test]
    async fn cancelled_turns_are_not_engine_failures_but_three_exits_are() {
        let pool = crate::storage::memory().await.unwrap();
        for outcome in [
            "ok",
            "ok",
            "MHC_CANCELLED",
            "MHC_CANCELLED",
            "MHC_CANCELLED",
        ] {
            record_call(&pool, outcome, 1).await;
        }
        let cancelled = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(
            (
                cancelled.engine_state.as_str(),
                cancelled.supervisor_healthy
            ),
            ("ready", true)
        );

        for _ in 0..3 {
            record_call(&pool, "MHC_ENGINE_EXITED", 0).await;
        }
        let exited = setup_status(&pool, ready()).await.unwrap();
        assert_eq!(exited.engine_state, "degraded");
        assert!(!exited.supervisor_healthy);
        assert_eq!(exited.engine_fault.unwrap().code, "MHC_ENGINE_EXITED");
    }

    #[tokio::test]
    async fn an_engine_that_is_not_installed_never_reads_degraded_from_call_rows() {
        let pool = crate::storage::memory().await.unwrap();
        for _ in 0..3 {
            record_call(&pool, "MHC_ENGINE_EXITED", 0).await;
        }
        let value = setup_status(&pool, EngineView::default()).await.unwrap();
        assert_eq!(value.engine_state, "absent");
        assert!(value.supervisor_healthy);
    }

    /// Admits one goal for the provisioned owner and moves it to `state` with `detail`.
    async fn goal_in(pool: &SqlitePool, message_id: &str, state: &str, detail: &str) -> String {
        use crate::goals::contract::RequirementSpec;
        use crate::supervisor::admission::{
            submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
        };
        let actor = ActorContext {
            principal: OWNER.into(),
            source_adapter: ChannelProvider::Cli,
            source_message_id: message_id.into(),
            source_body: "Create result.txt containing READY. Run the verifier.".into(),
            original_body: None,
            channel_binding_id: None,
            choices: OwnerChoices::default(),
        };
        let work = SubmitWork {
            project_id: None,
            host_id: None,
            kind: None,
            title: "Write result.txt".into(),
            instruction: "Create result.txt containing READY.".into(),
            requirements: vec![RequirementSpec {
                id: "r1".into(),
                text: "result.txt contains READY".into(),
                verifier: "verify.sh exits 0".into(),
            }],
            cwd: None,
            operations: OperationClass::BASELINE.to_vec(),
            turn_limit: None,
        };
        let SubmitOutcome::Admitted(work) = submit_work(
            pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            &actor,
            &work,
        )
        .await
        .unwrap() else {
            panic!("expected an admitted goal");
        };
        let goal_id = work.receipt.goal_id;
        set_goal(pool, &goal_id, state, detail).await;
        goal_id
    }

    async fn set_goal(pool: &SqlitePool, goal_id: &str, state: &str, detail: &str) {
        sqlx::query(
            "UPDATE supervisor_goals SET run_state = ?, state_detail = ? WHERE goal_id = ?",
        )
        .bind(state)
        .bind(detail)
        .bind(goal_id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_goal_that_cannot_launch_makes_the_supervisor_unhealthy_until_it_runs() {
        let pool = crate::storage::memory().await.unwrap();
        provision_owner(&pool, OWNER, "qa-supervisor", REPO, HOST, DIR)
            .await
            .unwrap();
        // A goal whose verifier failed is degraded work, not a supervisor that cannot launch.
        goal_in(
            &pool,
            "m-verify",
            "degraded",
            "VERIFIER_FAILED: verify.sh exited 1",
        )
        .await;
        let verifier = setup_status(&pool, ready()).await.unwrap();
        assert!(verifier.supervisor_healthy);
        assert!(verifier.engine_fault.is_none());

        let detail =
            "LAUNCH_FAILED: FERRYX_HUB_WORKSPACE is required before the hub can launch a pane";
        let launch = goal_in(&pool, "m-launch", "degraded", detail).await;
        let failed = setup_status(&pool, ready()).await.unwrap();
        assert!(!failed.supervisor_healthy);
        assert_eq!(
            failed.engine_state, "ready",
            "the engine itself is not degraded"
        );
        let fault = failed.engine_fault.unwrap();
        assert_eq!(fault.code, "GOAL_LAUNCH_FAILED");
        assert_eq!(
            fault.message,
            format!("1 goal(s) failed to launch: {detail}")
        );

        // The config-classified prefix counts the same way; an owner hold with it does not.
        let config = goal_in(
            &pool,
            "m-config",
            "degraded",
            "LAUNCH_FAILED_CONFIG: no workspace",
        )
        .await;
        let both = crate::supervisor::setup::goal_launch_fault(&pool)
            .await
            .unwrap()
            .unwrap();
        assert!(
            both.message.starts_with("2 goal(s) failed to launch: "),
            "{}",
            both.message
        );
        set_goal(
            &pool,
            &config,
            "awaiting_owner",
            "LAUNCH_FAILED_CONFIG: no workspace",
        )
        .await;

        // The launch-failed goal running again (a retry launched it) is healthy.
        set_goal(&pool, &launch, "running", detail).await;
        let running = setup_status(&pool, ready()).await.unwrap();
        assert!(running.supervisor_healthy);
        assert!(running.engine_fault.is_none());
    }
}
