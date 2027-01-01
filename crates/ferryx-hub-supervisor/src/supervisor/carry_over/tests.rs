//! The carry-over on a database at the schema of origin/main (migration 0958): the upgrade with its
//! copy, a carry-over cut off halfway, an upgrade cut off between migrations, and a second start.

use std::borrow::Cow;
use std::path::Path;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use super::*;
use crate::supervisor::pane_host::tests::{FakeHost, TempDir};

/// The last hub migration origin/main has.
const ORIGIN_MAIN_LAST: i64 = 958;
const OWNER: &str = "owner-1";
const SUPERVISOR: &str = "00000000-0000-4000-8000-000000000001";
const OPEN_QUESTION: &str = "00000000-0000-4000-8000-00000000000a";
const SHARED_QUESTION: &str = "00000000-0000-4000-8000-00000000000b";
/// Messages the fixture carries: two Telegram requests, an app request, the latest chat exchange,
/// the latest Telegram exchange and the private open question.
const CARRIED: i64 = 6;

/// A database of `path` migrated up to `last`, as a build with those migrations left it.
async fn open_at(path: &Path, last: i64) -> SqlitePool {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("open the fixture database");
    let migrator = sqlx::migrate::Migrator {
        migrations: Cow::Owned(
            crate::storage::migrator()
                .iter()
                .filter(|migration| migration.version <= last)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    migrator.run(&pool).await.expect("migrate the fixture");
    pool
}

async fn exec(pool: &SqlitePool, sql: &str, binds: &[&str]) {
    let mut query = sqlx::query(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    query.execute(pool).await.expect(sql);
}

/// What an origin/main hub leaves: chats on the core and on a direct harness, the app transcript,
/// owner requests in every state, an answered Telegram and Slack request, open questions and the
/// core's saved choice with a turn it was running.
async fn fixture(path: &Path) {
    let pool = open_at(path, ORIGIN_MAIN_LAST).await;
    let now = Utc::now().to_rfc3339();
    let earlier = (Utc::now() - chrono::Duration::minutes(30)).to_rfc3339();
    let now = now.as_str();
    let earlier = earlier.as_str();
    exec(
        &pool,
        "INSERT INTO supervisor_identity (supervisor_id, owner_principal, created_at) VALUES (?, ?, ?)",
        &[SUPERVISOR, OWNER, earlier],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO hub_meta (key, value) VALUES (?, ?)",
        &[
            CORE_SETTINGS_KEY,
            r#"{"core":{"harness":"omo-compatible","model":"m1"}}"#,
        ],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO hub_meta (key, value) VALUES ('supervisor_core_scope:abc', ?)",
        &[r#"{"harness":"omo-compatible","history":[],"running":{"requestId":"telegram:42:7","harness":"omo-compatible","thread":"t1","mcp":false,"resume":false,"cwd":""}}"#],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO supervisor_harnesses (id, name, kind, command, created_at, updated_at)
         VALUES ('claude-h', 'Claude', 'claude_code', 'claude', ?, ?)",
        &[earlier, earlier],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO supervisor_chat_threads
            (thread_id, title, host_id, harness_id, effort_override, created_at, updated_at)
         VALUES ('thr-core', 'Core chat', 'local',
                 (SELECT id FROM supervisor_harnesses WHERE kind = 'mhc'), 'high', ?, ?),
                ('thr-direct', 'Direct chat', 'local', 'claude-h', NULL, ?, ?)",
        &[earlier, now, earlier, now],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO supervisor_chat_turns (turn_id, thread_id, role, content, status, created_at, request_id)
         VALUES ('t-core-u', 'thr-core', 'user', 'core hello', 'completed', ?, 'chat-req-1'),
                ('t-core-a', 'thr-core', 'assistant', 'core reply', 'completed', ?, NULL),
                ('t-direct-u', 'thr-direct', 'user', 'direct secret', 'completed', ?, 'direct-req-1'),
                ('t-direct-a', 'thr-direct', 'assistant', 'direct answer', 'completed', ?, NULL)",
        &[earlier, earlier, now, now],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO supervisor_app_transcript (role, text, request_id, created_at)
         VALUES ('owner', 'app hello', 'app-1', 1), ('supervisor', 'app reply', 'app-1:reply', 2),
                ('owner', 'app full text', 'app-3', 3)",
        &[],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO chat_outbox (id, session_key, platform, text, created_at, delivered_at)
         VALUES (1, 'telegram-key', 'telegram', 'telegram reply', ?, ?),
                (2, 'slack-key', 'slack', 'shared reply', ?, ?)",
        &[earlier, earlier, earlier, earlier],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO owner_answer_obligations
            (adapter, conversation_id, source_message_id, channel_id, thread_id, turn_status,
             admitted_at, request_text, attempts, answered_at, answer_outbox_id)
         VALUES ('telegram', 'telegram:42', 'telegram:42:5', '42', NULL, 'answered', ?, 'telegram hello', 0, ?, 1),
                ('slack', 'C999', '1600.1', 'C999', '1600.1', 'answered', ?, 'shared words', 0, ?, 2),
                ('telegram', 'telegram:42', 'telegram:42:7', '42', NULL, 'running', ?, 'deploy it', 1, NULL, NULL),
                ('telegram', 'telegram:42', 'telegram:42:8', '42', NULL, 'queued', ?, 'run the build', 0, NULL, NULL),
                ('slack', 'C123', '1700.1', 'C123', '1700.1', 'queued', ?, 'shared request', 0, NULL, NULL),
                ('desktop', 'app', 'app-3', NULL, NULL, 'queued', ?, 'app full', 0, NULL, NULL)",
        &[earlier, earlier, earlier, earlier, now, now, now, now],
    )
    .await;
    for (question, adapter, channel) in [
        (OPEN_QUESTION, "telegram", "42"),
        (SHARED_QUESTION, "slack", "C123"),
    ] {
        exec(
            &pool,
            "INSERT INTO supervisor_questions
                (question_id, supervisor_id, owner_principal, adapter, conversation_id, channel_id,
                 missing, options_json, draft_json, status, created_at)
             VALUES (?, ?, ?, ?, ?, ?, 'project',
                     '[{\"id\":\"p1\",\"name\":\"web\"},{\"id\":\"p2\",\"name\":\"api\"}]',
                     '{\"work\":{\"title\":\"Fix login\"}}', 'open', ?)",
            &[
                question, SUPERVISOR, OWNER, adapter, channel, channel, earlier,
            ],
        )
        .await;
    }
    pool.close().await;
}

fn defaults() -> SessionDefaults {
    SessionDefaults {
        cwd: "/home/owner".to_owned(),
        choice: SessionChoice::agent("maho"),
    }
}

/// Rows of the earlier tables, which the carry-over never removes.
async fn old_rows(pool: &SqlitePool) -> (i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM supervisor_chat_threads),
                (SELECT COUNT(*) FROM supervisor_chat_turns),
                (SELECT COUNT(*) FROM supervisor_app_transcript),
                (SELECT COUNT(*) FROM owner_answer_obligations),
                (SELECT COUNT(*) FROM supervisor_questions)",
    )
    .fetch_one(pool)
    .await
    .expect("count the earlier rows")
}

async fn messages(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_messages")
        .fetch_one(pool)
        .await
        .expect("count messages")
}

async fn message(pool: &SqlitePool, request_id: &str) -> Option<(String, String, String, String)> {
    sqlx::query_as(
        "SELECT session, sender_kind, state, text FROM supervisor_messages WHERE request_id = ?",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await
    .expect("read a message")
}

async fn obligation_status(pool: &SqlitePool, source: &str) -> String {
    sqlx::query_scalar(
        "SELECT turn_status FROM owner_answer_obligations WHERE source_message_id = ?",
    )
    .bind(source)
    .fetch_one(pool)
    .await
    .expect("read an obligation")
}

async fn max_migration(path: &Path) -> i64 {
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("open the copy");
    let version = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .expect("read the copy's migrations");
    pool.close().await;
    version
}

#[tokio::test]
async fn an_origin_main_hub_is_upgraded_and_carried_over_once() {
    let dir = TempDir::new("carry-over-upgrade");
    let db = dir.0.join("hub.db");
    fixture(&db).await;
    let pool = crate::storage::connect_for_hub(&db).await.expect("upgrade");
    let before = old_rows(&pool).await;
    let outbox: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    let host = FakeHost::default();

    let report = run(&pool, &host, &defaults())
        .await
        .expect("carry over")
        .expect("the first start carries");

    // The copy is the database as origin/main left it.
    let copy = crate::storage::pane_sessions_backup(&db);
    assert_eq!(max_migration(&copy).await, ORIGIN_MAIN_LAST);
    assert_eq!(report.backup, Some(copy.to_string_lossy().into_owned()));
    // Nothing earlier is gone.
    assert_eq!(old_rows(&pool).await, before);
    assert_eq!(messages(&pool).await, CARRIED);
    assert_eq!(report.carried.len() as i64, CARRIED);
    // The interrupted turn is shown as unconfirmed, never run; a request that never started runs.
    let interrupted = message(&pool, "telegram:42:7").await.expect("carried");
    assert_eq!(interrupted.2, "uncertain");
    let queued = message(&pool, "telegram:42:8").await.expect("carried");
    assert_eq!(
        (queued.1.as_str(), queued.2.as_str(), queued.3.as_str()),
        ("owner", "accepted", "run the build")
    );
    let app = message(&pool, "app-3").await.expect("carried");
    assert_eq!(
        (app.2.as_str(), app.3.as_str()),
        ("accepted", "app full text")
    );
    // Seeds: the latest owner exchange of the core chat and of Telegram, finished.
    let chat_reply: Option<String> = sqlx::query_scalar(
        "SELECT json_extract(result_json, '$.text') FROM supervisor_messages
          WHERE request_id = 'chat-req-1' AND state = 'finished'",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(chat_reply.as_deref(), Some("core reply"));
    assert_eq!(
        message(&pool, "telegram:42:5").await.expect("seeded").2,
        "finished"
    );
    // The private open question keeps its id; the one of a shared channel is not carried.
    let question = message(&pool, OPEN_QUESTION).await.expect("carried");
    assert_eq!(
        (question.1.as_str(), question.2.as_str()),
        ("internal", "finished")
    );
    assert!(message(&pool, SHARED_QUESTION).await.is_none());
    // Nothing of a shared channel or a direct-harness thread reaches the owner's session, and
    // everything carried is the default session's.
    let leaked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_messages
          WHERE text LIKE '%shared%' OR text LIKE '%direct secret%'
             OR COALESCE(result_json, '') LIKE '%shared reply%'
             OR COALESCE(result_json, '') LIKE '%direct answer%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(leaked, 0);
    let elsewhere: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_messages WHERE session != 'default'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(elsewhere, 0);
    assert!(message(&pool, "slack:1700.1").await.is_none());
    // The earlier request runner never runs a carried request; an answered one stays answered.
    for source in ["telegram:42:7", "telegram:42:8", "app-3", "1700.1"] {
        assert_eq!(
            obligation_status(&pool, source).await,
            "carried",
            "{source}"
        );
    }
    assert_eq!(obligation_status(&pool, "telegram:42:5").await, "answered");
    assert_eq!(report.left.len(), 2);
    // The unconfirmed Telegram request and the shared Slack one are each told once.
    let told: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(told, outbox + 2);
    // The saved harness, model and effort became the default session's.
    let choice: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT agent, model, effort FROM supervisor_pane_sessions WHERE session = 'default'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        choice,
        (
            "maho".to_owned(),
            Some("m1".to_owned()),
            Some("high".to_owned())
        )
    );

    // A second start carries nothing again.
    assert!(run(&pool, &host, &defaults())
        .await
        .expect("second start")
        .is_none());
    assert_eq!(messages(&pool).await, CARRIED);
    let told_again: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(told_again, told);
}

#[tokio::test]
async fn a_carry_over_cut_off_halfway_leaves_nothing_and_the_next_start_finishes_it() {
    let dir = TempDir::new("carry-over-crash");
    let db = dir.0.join("hub.db");
    fixture(&db).await;
    let pool = crate::storage::connect_for_hub(&db).await.expect("upgrade");
    let host = FakeHost::default();

    let cut = carry(&pool, &host, &defaults(), Some(2)).await;

    assert!(cut.is_err());
    assert!(!finished(&pool).await.unwrap());
    assert_eq!(messages(&pool).await, 0);
    assert_eq!(obligation_status(&pool, "telegram:42:8").await, "queued");
    let default_session: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_pane_sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(default_session, 0);
    assert!(crate::storage::pane_sessions_backup(&db).exists());

    let report = run(&pool, &host, &defaults())
        .await
        .expect("the next start")
        .expect("it carries everything");
    assert_eq!(report.carried.len() as i64, CARRIED);
    assert_eq!(messages(&pool).await, CARRIED);
    assert_eq!(obligation_status(&pool, "telegram:42:8").await, "carried");
    assert!(run(&pool, &host, &defaults())
        .await
        .expect("third start")
        .is_none());
    assert_eq!(messages(&pool).await, CARRIED);
}

#[tokio::test]
async fn an_upgrade_cut_off_between_migrations_keeps_the_copy_of_the_earlier_build() {
    let dir = TempDir::new("carry-over-migrations");
    let db = dir.0.join("hub.db");
    fixture(&db).await;
    let copy = crate::storage::pane_sessions_backup(&db);
    // The first start copied the database, ran migrations up to 0960 and died.
    let first = open_at(&db, ORIGIN_MAIN_LAST).await;
    crate::storage::backup_once(&first, &copy)
        .await
        .expect("copy");
    first.close().await;
    let cut = open_at(&db, 960).await;
    cut.close().await;

    let pool = crate::storage::connect_for_hub(&db)
        .await
        .expect("the next start upgrades");

    assert_eq!(max_migration(&copy).await, ORIGIN_MAIN_LAST);
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'supervisor_carry_over')"
    )
    .fetch_one(&pool)
    .await
    .unwrap());
    let report = run(&pool, &FakeHost::default(), &defaults())
        .await
        .expect("carry over")
        .expect("carried");
    assert_eq!(report.backup, Some(copy.to_string_lossy().into_owned()));
}

#[tokio::test]
async fn a_core_agent_no_pane_runs_leaves_the_default_choice_with_the_reason() {
    let dir = TempDir::new("carry-over-choice");
    let db = dir.0.join("hub.db");
    fixture(&db).await;
    let pool = crate::storage::connect_for_hub(&db).await.expect("upgrade");
    sqlx::query("UPDATE hub_meta SET value = ? WHERE key = ?")
        .bind(r#"{"core":{"harness":"omp"}}"#)
        .bind(CORE_SETTINGS_KEY)
        .execute(&pool)
        .await
        .unwrap();

    // Whether a pane runs the core's agent is the pane host's answer.
    let host = FakeHost::default();
    host.state().refused_agents.insert("omp".to_owned());
    let report = run(&pool, &host, &defaults())
        .await
        .expect("carry over")
        .expect("carried");

    assert_eq!(
        (report.agent.as_str(), report.model.as_deref()),
        ("maho", None)
    );
    assert!(report.choice_note.is_some());
}

/// What origin/main's headless conversation leaves when an update comes while the owner's app
/// turns run (LiveC d7): a turn it finished before it handed over, one it had started and one it
/// had not. The new build's default session starts its first conversation knowing all of it, from
/// its instructions: nothing earlier is typed into the pane as a turn, so no earlier request runs
/// again. The started one is marked cut off there, and the owner is told what it asked and that he
/// can send it again; the one that never started is carried to run once.
#[tokio::test]
async fn an_update_never_types_a_turn_origin_main_started_into_the_new_session() {
    use crate::supervisor::pane_session::{tests::rig_on, Demand};

    let dir = TempDir::new("carry-over-started");
    let db = dir.0.join("hub.db");
    let main = open_at(&db, ORIGIN_MAIN_LAST).await;
    let now = Utc::now().to_rfc3339();
    let now = now.as_str();
    exec(
        &main,
        "INSERT INTO supervisor_identity (supervisor_id, owner_principal, created_at) VALUES (?, ?, ?)",
        &[SUPERVISOR, OWNER, now],
    )
    .await;
    exec(
        &main,
        "INSERT INTO supervisor_app_transcript (role, text, request_id, created_at)
         VALUES ('owner', 'append a line to started.txt', 'app-started', 1),
                ('owner', 'tell me the weather', 'app-queued', 2),
                ('owner', 'echo run >> d7-run.txt', 'd7-run', 3),
                ('supervisor', 'D7-DONE', 'd7-run:reply', 4)",
        &[],
    )
    .await;
    exec(
        &main,
        "INSERT INTO owner_answer_obligations
            (adapter, conversation_id, source_message_id, turn_status, admitted_at, request_text,
             attempts, answered_at)
         VALUES ('desktop', 'app', 'd7-run', 'answered', ?, 'echo run >> d7-run.txt', 0, ?),
                ('desktop', 'app', 'app-started', 'running', ?, 'append a line to started.txt', 0, NULL),
                ('desktop', 'app', 'app-queued', 'queued', ?, 'tell me the weather', 0, NULL)",
        &[now, now, now, now],
    )
    .await;
    main.close().await;
    let pool = crate::storage::connect_for_hub(&db).await.expect("upgrade");
    let host = FakeHost::default();
    run(&pool, &host, &defaults())
        .await
        .expect("carry over")
        .expect("the first start carries");
    let rig = rig_on(pool.clone()).await;
    let demand = Demand {
        idle: true,
        fresh_process: false,
        start: false,
        stop: false,
    };

    rig.sessions
        .ensure("default", demand)
        .await
        .expect("the default session starts");

    let launches = rig.host.state().launches.clone();
    assert_eq!(launches.len(), 1);
    // Nothing is typed into the new conversation: an earlier request typed there is new work.
    assert!(launches[0].prompt.is_none(), "{:?}", launches[0].prompt);
    let file = launches[0]
        .instructions_file
        .as_ref()
        .expect("the session's instructions");
    let known = std::fs::read_to_string(file).expect("read the instructions");
    assert!(known.contains("echo run >> d7-run.txt"), "{known}");
    assert!(known.contains("[supervisor] D7-DONE"), "{known}");
    let started = known
        .find("append a line to started.txt")
        .expect("the started request is known");
    assert!(
        known[started..].contains("[note] An update or restart cut this message off"),
        "{known}"
    );
    assert!(!known.contains("tell me the weather"), "{known}");
    // The started request is not run again, and the owner hears what it asked.
    let (state, detail): (String, Option<String>) = sqlx::query_as(
        "SELECT state, detail FROM supervisor_messages WHERE request_id = 'app-started'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, "uncertain");
    let told = reply_text(MessageState::Uncertain, None, detail.as_deref());
    assert!(told.contains("append a line to started.txt"), "{told}");
    // The one that never started runs once, as a message of its own.
    let queued = message(&pool, "app-queued").await.expect("carried");
    assert_eq!(queued.2, "accepted");
    for source in ["app-started", "app-queued"] {
        assert_eq!(
            obligation_status(&pool, source).await,
            "carried",
            "{source}"
        );
    }

    // A second start carries nothing, and a later new conversation types nothing either.
    let carried = messages(&pool).await;
    assert!(run(&pool, &host, &defaults())
        .await
        .expect("second start")
        .is_none());
    assert_eq!(messages(&pool).await, carried);
    let live = rig.sessions.ensure("default", demand).await.unwrap();
    rig.host
        .close(&live.pane, crate::supervisor::pane_host::PaneClose::Done)
        .await
        .unwrap();
    rig.host.state().failing_resumes = true;
    rig.sessions.ensure("default", demand).await.unwrap();
    let launches = rig.host.state().launches.clone();
    assert!(launches.len() >= 2, "{launches:?}");
    assert!(launches.iter().all(|launch| launch.prompt.is_none()));
}
