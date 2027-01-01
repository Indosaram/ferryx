//! Archive on first standby, adoptable listing and owner-triggered adoption (plan todo 13).
//! Files live in per-test temp directories; nothing waits on time.
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::*;
use crate::checkpoint::{export, ExportRequest, SUPERVISOR_IDENTITY_MISMATCH};
use crate::checkpoint_import::{default_private_writer, import, ImportOptions};
use crate::supervisor::provision_owner;
use crate::supervisor::request::{self, RequestContext};
use crate::supervisor::ChannelProvider;

const OWNER: &str = "owner:u1";
const REPO: &str = "github.com/example/ferryx";
const NOW: i64 = 1_800_000_000;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ferryx-adopt-{name}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn context() -> RequestContext {
    RequestContext {
        principal: OWNER.into(),
        adapter: ChannelProvider::DESKTOP,
        channel_binding_id: None,
        control: None,
        memory: None,
        runtime: crate::supervisor::SupervisorRuntime::of_test_thread(),
    }
}

async fn provisioned(pool: &SqlitePool, host: &str) -> String {
    let (identity, _, _) = provision_owner(pool, OWNER, "ferryx", REPO, host, "/repo/.git")
        .await
        .unwrap();
    identity.supervisor_id
}

/// Submits one goal through the shared request service and returns its goal id.
async fn submit(pool: &SqlitePool, request_id: &str, text: &str) -> String {
    let answer = request::handle(
        pool,
        &context(),
        json!({"requestId": request_id, "action": "submit", "payload": {
            "request": text,
            "work": {"title": format!("Goal {request_id}"), "instruction": text,
                "requirements": [{"id": "r1", "text": "result.txt contains READY", "verifier": "verify.sh exits 0"}],
                "operations": ["edit", "test"]}}}),
    )
    .await
    .unwrap();
    assert_eq!(answer["outcome"], "admitted", "{answer}");
    answer["receipt"]["goal_id"].as_str().unwrap().to_owned()
}

/// Admits one open goal through the store and returns its goal id.
async fn admit(pool: &SqlitePool, request_id: &str, text: &str) -> String {
    ferryx_hub_work::testkit::admit_as(pool, request_id, |request| {
        request.source_adapter = ChannelProvider::DESKTOP;
        request.body = text.to_owned();
        request.instruction = text.to_owned();
        request.title = format!("Goal {request_id}");
        request.requirements = vec![crate::goals::contract::RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }];
        request.operation_grant = vec![OperationClass::Edit, OperationClass::Test];
    })
    .await
    .unwrap()
    .goal_id
}

/// A second machine's hub with its own identity: one open goal and one completed goal.
///
/// Written through a file pool of exactly one connection (the hub's own options and
/// migrations), which the fixture then takes back and closes itself. `Pool::close` alone does
/// not prove the file is closed in sqlx 0.8.6: a dropped connection's `return_to_pool` task
/// can still hold it, counted in `size()`, after `close()` returned, and closes it later on
/// its worker thread with nothing to await (Windows: "database is locked", 2026-11-02). With
/// one connection, `acquire` waits until that task has handed the connection back; `detach`
/// removes it from the pool, and `SqliteConnection::close` returns only once its worker
/// thread has closed the SQLite handle.
async fn second_machine(dir: &Path) -> (String, String, String) {
    use sqlx::sqlite::{
        SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
    };
    use sqlx::Connection;
    let options = SqliteConnectOptions::new()
        .filename(dir.join(LIVE_DB))
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(crate::storage::BUSY_TIMEOUT);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    crate::storage::migrate(&pool).await.unwrap();
    let supervisor_id = provisioned(&pool, "local").await;
    let open = admit(&pool, "slack-1", "Create result.txt containing READY.").await;
    let done = admit(&pool, "slack-2", "Write the release notes.").await;
    ferryx_hub_work::testkit::put(&pool, &done, ferryx_hub_work::Phase::Done, &[])
        .await
        .unwrap();
    let connection = pool.acquire().await.unwrap().detach();
    pool.close().await;
    connection.close().await.unwrap();
    (supervisor_id, open, done)
}

async fn goal_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goals")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn fingerprint(path: &Path) -> (Vec<u8>, std::time::SystemTime) {
    (
        fs::read(path).unwrap(),
        fs::metadata(path).unwrap().modified().unwrap(),
    )
}

/// The entry names of `dir`, sorted.
fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Opens `db` once in rollback-journal mode with an awaited close (a single
/// `SqliteConnection`, whose `close` waits for its worker thread to shut down) and pins that
/// no `-wal`/`-shm` is left beside it, so a later snapshot of the hub directory is stable.
async fn settle(db: &Path) {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
    use sqlx::{ConnectOptions, Connection};
    let connection = SqliteConnectOptions::new()
        .filename(db)
        .journal_mode(SqliteJournalMode::Delete)
        .connect()
        .await
        .unwrap();
    connection.close().await.unwrap();
    for suffix in ["-wal", "-shm"] {
        let mut name = db.as_os_str().to_owned();
        name.push(suffix);
        assert!(
            !PathBuf::from(name).exists(),
            "{suffix} is gone once settled"
        );
    }
}

#[tokio::test]
async fn standby_archives_once_and_lists_only_open_goals() {
    let dir = temp_dir("archive");
    let (supervisor_id, open, done) = second_machine(&dir).await;
    let live_before = fs::read(dir.join(LIVE_DB)).unwrap();

    let archive = archive_before_replace(&dir, NOW)
        .unwrap()
        .expect("first standby archives");
    assert_eq!(archive, dir.join(format!("{ARCHIVE_PREFIX}{NOW}")));
    assert_eq!(fs::read(&archive).unwrap(), live_before);
    assert!(
        dir.join(LIVE_DB).exists(),
        "the live database is never moved or deleted"
    );
    // A second standby (another daemon start) is a no-op.
    assert_eq!(archive_before_replace(&dir, NOW + 60).unwrap(), None);
    assert!(!dir.join(format!("{ARCHIVE_PREFIX}{}", NOW + 60)).exists());

    let listed = adoptable_goals(&dir, "Laptop B", None).await.unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].goal_id, open);
    assert_eq!(listed[0].from_machine, "Laptop B");
    assert_eq!(listed[0].supervisor_id, supervisor_id);
    assert_eq!(listed[0].title, "Goal slack-1");
    assert!(listed.iter().all(|goal| goal.goal_id != done));
    fs::remove_dir_all(&dir).unwrap();
}

/// An archive is read as it is, so one of a build without the work core lists its open goals too.
#[tokio::test]
async fn an_archive_of_the_old_shape_lists_its_open_goals() {
    let dir = temp_dir("old-shape");
    let path = dir.join(LIVE_DB);
    let pool = ferryx_hub_work::testkit::old_database(&path).await.unwrap();
    for sql in [
        "INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at) VALUES('aaaaaaaa-0000-4000-8000-000000000001','owner:u1','now')",
        "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
         VALUES('cccccccc-0000-4000-8000-000000000003','aaaaaaaa-0000-4000-8000-000000000001','ferryx','github.com/example/ferryx','now')",
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals, last_activity_at)
         VALUES('open','Open goal','lead','/tmp','lead','working','file a','now'),
               ('done','Done goal','lead','/tmp','lead','verified_done','file a','now')",
        "INSERT INTO lane_goal(lane_key, updated_at) VALUES('open','now'), ('done','now')",
        "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal, run_state, created_at, updated_at)
         VALUES('dddddddd-0000-4000-8000-000000000001','aaaaaaaa-0000-4000-8000-000000000001','cccccccc-0000-4000-8000-000000000003','open','owner:u1','running','now','now'),
               ('dddddddd-0000-4000-8000-000000000002','aaaaaaaa-0000-4000-8000-000000000001','cccccccc-0000-4000-8000-000000000003','done','owner:u1','completed','now','now')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    fs::rename(&path, dir.join(format!("{ARCHIVE_PREFIX}{NOW}"))).unwrap();

    let goals = archived_goals(&dir).await.unwrap();

    let found: Vec<(&str, &str)> = goals
        .iter()
        .map(|g| (g.goal_id.as_str(), g.run_state.as_str()))
        .collect();
    assert_eq!(found, [("dddddddd-0000-4000-8000-000000000001", "running")]);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_hub_without_a_database_or_archive_has_nothing_to_archive_or_adopt() {
    let dir = temp_dir("empty");
    assert_eq!(archive_before_replace(&dir, NOW).unwrap(), None);
    assert!(adoptable_goals(&dir, "Laptop B", None)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        adopt_archived(&dir, &AdoptSelection::All, |_| async { Ok(json!({})) })
            .await
            .unwrap_err()
            .code(),
        "NOT_FOUND"
    );
    fs::remove_dir_all(&dir).unwrap();
}

/// Adopt sends each open goal once under `archived:<supervisor>:<goal>`; a re-adopt returns
/// the holder's same goal (the source id is the idempotency key) and the archive is never
/// written. Dropping the source id from the envelope makes the re-adopt admit a second goal.
#[tokio::test]
async fn adopt_submits_each_goal_once_and_re_adopt_is_idempotent() {
    let dir = temp_dir("adopt");
    let (supervisor_id, open, _) = second_machine(&dir).await;
    let archive = archive_before_replace(&dir, NOW).unwrap().unwrap();
    let archived = fingerprint(&archive);

    let holder = crate::storage::memory().await.unwrap();
    let holder_supervisor = provisioned(&holder, "machine:laptop-a").await;
    assert_ne!(
        holder_supervisor, supervisor_id,
        "two identities before adoption"
    );
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let send = |envelope: Value| {
        let pool = holder.clone();
        let sent = std::sync::Arc::clone(&sent);
        async move {
            sent.lock().unwrap().push(envelope.clone());
            request::handle(&pool, &context(), envelope).await
        }
    };

    let first = adopt_archived(&dir, &AdoptSelection::All, send)
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    assert!(first[0].adopted, "{:?}", first[0]);
    let source = format!("archived:{supervisor_id}:{open}");
    assert_eq!(first[0].source_id, source);
    assert_eq!(sent.lock().unwrap()[0]["requestId"], source.as_str());
    let holder_goal = first[0].answer.as_ref().unwrap()["receipt"]["goal_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(goal_count(&holder).await, 1);
    let (body, owner_supervisor): (String, String) = sqlx::query_as(
        "SELECT body, supervisor_id FROM supervisor_requests WHERE source_message_id = ?",
    )
    .bind(&source)
    .fetch_one(&holder)
    .await
    .unwrap();
    assert_eq!(
        body, "Create result.txt containing READY.",
        "the original request text"
    );
    assert_eq!(
        owner_supervisor, holder_supervisor,
        "adopted into the holder's identity"
    );

    // Recorded in the ledger, so no longer adoptable; `--all` sends nothing again.
    let ledger = adopted(&dir).unwrap();
    assert_eq!(ledger.len(), 1);
    assert_eq!(
        ledger[0].holder_goal_id.as_deref(),
        Some(holder_goal.as_str())
    );
    assert!(adoptable_goals(&dir, "Laptop B", None)
        .await
        .unwrap()
        .is_empty());
    let again = adopt_archived(&dir, &AdoptSelection::All, send)
        .await
        .unwrap();
    assert!(again.is_empty());

    // An explicit re-adopt reaches the holder and returns the same goal.
    let re = adopt_archived(&dir, &AdoptSelection::Goal(open.clone()), send)
        .await
        .unwrap();
    assert_eq!(re.len(), 1);
    let answer = re[0].answer.as_ref().unwrap();
    assert_eq!(answer["duplicate"], true, "{answer}");
    assert_eq!(answer["receipt"]["goal_id"], holder_goal.as_str());
    assert_eq!(
        goal_count(&holder).await,
        1,
        "a re-adopt admits nothing new"
    );
    assert_eq!(adopted(&dir).unwrap().len(), 1);

    assert_eq!(
        fingerprint(&archive),
        archived,
        "the archive is never written"
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_failed_send_is_not_recorded_and_stays_adoptable() {
    let dir = temp_dir("failed");
    let (_, open, _) = second_machine(&dir).await;
    archive_before_replace(&dir, NOW).unwrap().unwrap();
    let refused = adopt_archived(&dir, &AdoptSelection::All, |_| async {
        Err(crate::holder::standby_failure(
            Some("laptop-a"),
            Some("Laptop A"),
        ))
    })
    .await
    .unwrap();
    assert_eq!(refused.len(), 1);
    assert!(!refused[0].adopted);
    assert_eq!(
        refused[0].error.as_ref().unwrap()["code"],
        "SUPERVISOR_STANDBY"
    );
    assert!(adopted(&dir).unwrap().is_empty());
    let listed = adoptable_goals(&dir, "Laptop B", None).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].goal_id, open);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn only_archived_source_ids_parse() {
    assert_eq!(
        parse_archived_source("archived:sup-1:goal-1"),
        Some(("sup-1".to_owned(), "goal-1".to_owned()))
    );
    for other in [
        "slack-1",
        "archived:",
        "archived:sup",
        "archived::g",
        "archived:s:g:x",
    ] {
        assert_eq!(parse_archived_source(other), None, "{other}");
    }
}

/// The `--replace-local` move path: a target holding another supervisor refuses the import
/// with `SUPERVISOR_IDENTITY_MISMATCH` until it archives itself; after
/// `archive_before_replace` the same import stages.
#[tokio::test]
async fn replace_local_archives_then_imports() {
    let root = temp_dir("replace");
    let source = root.join("source");
    fs::create_dir_all(&source).unwrap();
    let pool = crate::storage::connect(&source.join(LIVE_DB))
        .await
        .unwrap();
    provisioned(&pool, "local").await;
    let exported = export(
        &pool,
        &ExportRequest::new(
            source.clone(),
            "machine-a".into(),
            root.join("checkpoint.tar.zst"),
            default_private_writer(),
        ),
    )
    .await
    .unwrap();
    pool.close().await;

    let target = root.join("target");
    fs::create_dir_all(&target).unwrap();
    second_machine(&target).await;
    let options = || ImportOptions {
        memory_root: root.join("memory-agents"),
        env_file: target.join("env"),
        profile_omo_jsonc: None,
        now_ts: NOW,
        write_private: default_private_writer(),
    };
    let refused = import(&exported.path, &target, "machine-b", &[], options())
        .await
        .unwrap_err();
    assert_eq!(refused.code(), SUPERVISOR_IDENTITY_MISMATCH);

    let archive = archive_before_replace(&target, NOW).unwrap().unwrap();
    import(&exported.path, &target, "machine-b", &[], options())
        .await
        .unwrap();
    assert!(
        target.join("hub.sqlite.incoming").exists(),
        "the checkpoint is staged"
    );
    assert!(archive.exists(), "the archive stays");
    assert_eq!(
        adoptable_goals(&target, "Laptop B", None)
            .await
            .unwrap()
            .len(),
        1
    );
    fs::remove_dir_all(&root).unwrap();
}

/// A former holder that moved away and is now standby for a holder of its own supervisor
/// identity: nothing is archived and nothing is adoptable (the holder already has its goals).
#[tokio::test]
async fn a_standby_of_the_holders_own_identity_archives_nothing() {
    let dir = temp_dir("same-identity");
    let (supervisor_id, _, _) = second_machine(&dir).await;
    settle(&dir.join(LIVE_DB)).await;
    let live = fingerprint(&dir.join(LIVE_DB));
    let before = listing(&dir);

    let archived = archive_for_holder(&dir, Some(supervisor_id.as_str()), NOW)
        .await
        .unwrap();
    assert_eq!(archived, None);
    assert_eq!(latest_archive(&dir).unwrap(), None, "no archive is written");
    // The identity is read from a scratch copy that is removed again: the live database is
    // never opened (no -wal/-shm of a reader appears, nothing stays open on Windows).
    assert_eq!(listing(&dir), before, "the hub directory is left as it was");
    assert_eq!(
        fingerprint(&dir.join(LIVE_DB)),
        live,
        "the live database is untouched"
    );
    assert!(
        adoptable_goals(&dir, "Laptop B", Some(supervisor_id.as_str()))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(adoptable_goals(&dir, "Laptop B", None)
        .await
        .unwrap()
        .is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

/// The holder's identity not known yet: the archive waits; once it is known and differs,
/// the hub is archived once and its open goals are adoptable.
#[tokio::test]
async fn a_standby_archives_only_once_a_different_holder_identity_is_known() {
    let dir = temp_dir("other-identity");
    let (supervisor_id, open, _) = second_machine(&dir).await;
    let holder = uuid::Uuid::new_v4().to_string();
    assert_ne!(holder, supervisor_id);

    assert_eq!(archive_for_holder(&dir, None, NOW).await.unwrap(), None);
    assert_eq!(
        latest_archive(&dir).unwrap(),
        None,
        "unknown holder identity defers"
    );

    let archive = archive_for_holder(&dir, Some(holder.as_str()), NOW)
        .await
        .unwrap()
        .expect("a different holder identity archives");
    assert_eq!(archive, dir.join(format!("{ARCHIVE_PREFIX}{NOW}")));
    assert_eq!(
        archive_for_holder(&dir, Some(holder.as_str()), NOW + 60)
            .await
            .unwrap(),
        None
    );
    let listed = adoptable_goals(&dir, "Laptop B", Some(holder.as_str()))
        .await
        .unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].goal_id, open);
    assert_eq!(listed[0].supervisor_id, supervisor_id);
    fs::remove_dir_all(&dir).unwrap();
}

/// An archive already written for the holder's own identity (before this check existed) is
/// never listed as adoptable while the holder's identity is known.
#[tokio::test]
async fn adoptable_goals_skip_an_archive_of_the_holders_identity() {
    let dir = temp_dir("filter");
    let (supervisor_id, _, _) = second_machine(&dir).await;
    archive_before_replace(&dir, NOW).unwrap().unwrap();

    assert_eq!(
        adoptable_goals(&dir, "Laptop B", None).await.unwrap().len(),
        1
    );
    assert!(
        adoptable_goals(&dir, "Laptop B", Some(supervisor_id.as_str()))
            .await
            .unwrap()
            .is_empty()
    );
    fs::remove_dir_all(&dir).unwrap();
}

/// A standby learns the holder's supervisor id from the holder's checkpoint manifest.
#[tokio::test]
async fn the_holder_identity_is_read_from_its_checkpoint() {
    let root = temp_dir("manifest");
    let source = root.join("source");
    fs::create_dir_all(&source).unwrap();
    let pool = crate::storage::connect(&source.join(LIVE_DB))
        .await
        .unwrap();
    let supervisor_id = provisioned(&pool, "local").await;
    let exported = export(
        &pool,
        &ExportRequest::new(
            source.clone(),
            "machine-a".into(),
            root.join("checkpoint.tar.zst"),
            default_private_writer(),
        ),
    )
    .await
    .unwrap();
    pool.close().await;

    assert_eq!(
        checkpoint_supervisor_id(&exported.path).unwrap().as_deref(),
        Some(supervisor_id.as_str())
    );
    fs::remove_dir_all(&root).unwrap();
}
