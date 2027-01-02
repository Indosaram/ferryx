//! The cut-over to the work core: every old state converts, the hub alone converts, and it keeps
//! a copy of what it converted.

#[path = "support/old_states.rs"]
mod old_states;

use std::path::{Path, PathBuf};

use ferryx_hub_core::error::HUB_UPGRADE_PENDING;
use ferryx_hub_core::storage;
use ferryx_hub_core::supervisor::dispatch_request_id;
use old_states::{fill, goal_id, old_database, BEFORE};
use sqlx::SqlitePool;

/// A filled database of the old build, closed as a stopped hub leaves it.
async fn stopped(dir: &Path, cases: &[old_states::Case]) -> PathBuf {
    let path = dir.join("hub.sqlite");
    let pool = old_database(&path).await;
    fill(&pool, cases).await;
    storage::close_fully(&pool).await;
    path
}

async fn newest(path: &Path) -> i64 {
    let pool = storage::connect_readonly(path).await.expect("readable");
    let version = number(&pool, "SELECT max(version) FROM _sqlx_migrations").await;
    storage::close_fully(&pool).await;
    version
}

async fn number(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

async fn refused(pool: &SqlitePool, sql: &str, with: &str, what: &str) {
    match sqlx::query(sql).execute(pool).await {
        Ok(_) => panic!("{what}: accepted"),
        Err(error) => assert!(error.to_string().contains(with), "{what}: {error}"),
    }
}

#[tokio::test]
async fn work_core_converts_every_old_state() {
    let dir = tempfile::tempdir().unwrap();
    let cases = old_states::all();
    assert_eq!(old_states::named().len(), 61);
    assert_eq!(old_states::held().len(), 882);
    let path = stopped(dir.path(), &cases).await;

    let pool = storage::connect_for_hub(&path).await.expect("converted");

    let mut wrong = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        check(&pool, index, case, &mut wrong).await;
    }
    assert!(wrong.is_empty(), "{}\n{}", wrong.len(), wrong.join("\n"));
    for (sql, what) in [
        (
            "SELECT count(*) FROM supervisor_dispatches WHERE state = 'ready' AND request_id <>
             'sv-' || goal_id || '-r' || goal_revision || '-d' || ordinal",
            "a request id has the wrong form",
        ),
        (
            "SELECT count(*) FROM work_blocks b JOIN supervisor_goals g USING(goal_id)
              WHERE b.kind = 'run_failed' AND g.phase IN ('sending','running')",
            "run_failed over an attempt that may still run",
        ),
        (
            "SELECT count(*) FROM work_blocks b LEFT JOIN work_outbox o USING(notice_key)
              WHERE b.notice_key IS NOT NULL AND o.notice_key IS NULL",
            "a block names a notice that does not exist",
        ),
        (
            "SELECT count(*) FROM (SELECT 1 FROM work_blocks WHERE kind = 'owner_decision'
              AND closed_at_ms IS NULL GROUP BY goal_id HAVING count(*) > 1)",
            "a goal asks the owner for two decisions at once",
        ),
        (
            "SELECT count(*) FROM supervisor_goals g WHERE phase = 'queued' AND
               (SELECT count(*) FROM supervisor_dispatches d
                 WHERE d.goal_id = g.goal_id AND d.state = 'ready') <>
               (SELECT count(*) = 0 FROM work_blocks b
                 WHERE b.goal_id = g.goal_id AND b.ref = 'NOTHING_TO_SEND')",
            "queued work has neither one ready dispatch nor the question for an instruction",
        ),
        (
            "SELECT count(*) FROM work_outbox o JOIN supervisor_goals g USING(goal_id)
              WHERE g.phase IN ('done','cancelled')",
            "a finished goal got an upgrade notice",
        ),
        (
            "SELECT count(*) FROM supervisor_pending_wakes
              WHERE (consumed_at IS NULL) <> (cause = 'report')",
            "a wake the phase replaced is still open, or a report wake was consumed",
        ),
        (
            "SELECT count(*) FROM pragma_foreign_key_check",
            "foreign keys",
        ),
    ] {
        assert_eq!(number(&pool, sql).await, 0, "{what}");
    }
    assert_eq!(
        number(&pool, "SELECT count(*) FROM supervisor_goals").await,
        i64::try_from(cases.len()).unwrap(),
        "a goal was lost"
    );
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(integrity, "ok");
    refusals(&pool, &cases).await;
    storage::close_fully(&pool).await;
}

async fn check(pool: &SqlitePool, index: usize, case: &old_states::Case, wrong: &mut Vec<String>) {
    let id = goal_id(index);
    let name = &case.name;
    let (phase, run_state, request, attempt, deadline, observed): (
        String,
        String,
        i64,
        Option<i64>,
        Option<i64>,
        bool,
    ) = sqlx::query_as(
        "SELECT phase, run_state, request_revision, attempt_revision, phase_deadline_ms, observed
           FROM supervisor_goals WHERE goal_id = ?",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    let blocks: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM work_blocks WHERE goal_id = ? AND closed_at_ms IS NULL ORDER BY kind",
    )
    .bind(&id)
    .fetch_all(pool)
    .await
    .unwrap();
    let waiting: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT d.request_id, d.goal_revision, d.ordinal FROM supervisor_dispatches d
           JOIN supervisor_goals g USING(goal_id)
          WHERE d.goal_id = ? AND d.state = 'ready' AND d.goal_revision = g.request_revision",
    )
    .bind(&id)
    .fetch_all(pool)
    .await
    .unwrap();
    let session: Option<String> = sqlx::query_scalar(
        "SELECT provider_session_id FROM supervisor_execution_bindings WHERE goal_id = ?",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut expect = |ok: bool, what: String| {
        if !ok {
            wrong.push(format!("{name}: {what}"));
        }
    };

    expect(phase == case.phase, format!("phase {phase}"));
    expect(blocks == case.blocks, format!("blocks {blocks:?}"));
    let readers = case.run.unwrap_or(case.state);
    expect(
        run_state == readers,
        format!("readers see {run_state}, wanted {readers}"),
    );
    let one = waiting.len() == 1;
    expect(
        case.phase != "queued"
            || one
            || (waiting.is_empty() && case.blocks.contains(&"owner_decision")),
        format!("{} instructions to send", waiting.len()),
    );
    for (request_id, revision, ordinal) in &waiting {
        expect(
            *request_id == dispatch_request_id(&id, *revision, *ordinal),
            format!("request id {request_id}"),
        );
    }
    if case.observed {
        // A correction that waits on the owner's session, or for another worker.
        let corrected = case.dispatches.len() > 1;
        expect(
            waiting.len() == usize::from(corrected),
            format!("{} instructions wait", waiting.len()),
        );
        let kept = if case.phase == "queued" {
            !observed && session.is_none()
        } else {
            observed && session.as_deref() == Some("pane")
        };
        expect(kept, format!("bound to {session:?}, observed {observed}"));
    }
    if case.launched {
        expect(
            session.as_deref() == Some("pane-9"),
            format!("bound to {session:?}"),
        );
    }
    let live: Vec<String> = sqlx::query_scalar(
        "SELECT run_id FROM supervisor_goal_runs WHERE goal_id = ? AND state IN ('queued','running')",
    )
    .bind(&id)
    .fetch_all(pool)
    .await
    .unwrap();
    expect(live.len() <= 1, format!("live runs {live:?}"));
    if name == "claimed, run row not yet named" {
        expect(
            live == [format!("row-{index}")],
            format!("the old run row is not reused: {live:?}"),
        );
    }
    if let Some(chosen) = case.binding {
        expect(session.is_some() == chosen, format!("bound to {session:?}"));
    }
    expect(
        !matches!(case.phase, "sending" | "checking") || deadline.is_some(),
        "no deadline".to_owned(),
    );
    if let Some((wanted_request, wanted_attempt)) = case.rev {
        expect(
            request == wanted_request && attempt == Some(wanted_attempt),
            format!("revisions {request}/{attempt:?}"),
        );
    }
    expect(
        case.phase != "checking" || Some(request) == attempt,
        "checks a result from before the correction".to_owned(),
    );
    if name == "paused live run with a correction" {
        expect(one, "the correction is not queued".to_owned());
    }
    if name == "running asks" {
        // A live question is named by the request whose run asked.
        let named: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM work_blocks b JOIN supervisor_dispatches d
                 ON d.goal_id = b.goal_id AND d.request_id = b.ref AND d.state = 'started'
              WHERE b.goal_id = ? AND b.kind = 'worker_question'",
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap();
        expect(named == 1, "a live question lost its request id".to_owned());
    }
}

/// What the converted database refuses, and what still follows from a block.
async fn refusals(pool: &SqlitePool, cases: &[old_states::Case]) {
    let of = |name: &str| goal_id(cases.iter().position(|c| c.name == name).unwrap());
    let insert = "INSERT INTO work_blocks(goal_id,kind,releaser,goal_revision,opened_at_ms";
    refused(
        pool,
        "UPDATE supervisor_goals SET run_state = 'ready'",
        "generated column",
        "an old direct run_state write",
    )
    .await;
    refused(
        pool,
        &format!(
            "UPDATE supervisor_goals SET phase = 'queued' WHERE goal_id = '{}'",
            of("completed")
        ),
        "WORK_TERMINAL_IS_FINAL",
        "reopening a finished goal",
    )
    .await;
    refused(
        pool,
        &format!(
            "UPDATE supervisor_goals SET phase = 'done' WHERE goal_id = '{}'",
            of("asked after run")
        ),
        "WORK_TERMINAL_HAS_OPEN_BLOCK",
        "finishing over an open block",
    )
    .await;
    refused(
        pool,
        &format!(
            "{insert}) VALUES('{}','child_goal','dependency',1,1)",
            of("ready")
        ),
        "CHECK constraint",
        "a wait with neither a notice nor an escalation time",
    )
    .await;
    refused(
        pool,
        &format!(
            "{insert},escalate_at_ms) VALUES('{}','owner_pause','owner',1,1,9)",
            of("ready")
        ),
        "CHECK constraint",
        "an owner block without a notice",
    )
    .await;

    let judged = of("verifying");
    for sql in [
        "UPDATE supervisor_goals SET verify_judge_failures = 3 WHERE goal_id = ?",
        "UPDATE supervisor_goals SET phase = 'queued' WHERE goal_id = ?",
    ] {
        sqlx::query(sql).bind(&judged).execute(pool).await.unwrap();
    }
    let failures: i64 =
        sqlx::query_scalar("SELECT verify_judge_failures FROM supervisor_goals WHERE goal_id = ?")
            .bind(&judged)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        failures, 0,
        "the checker's backoff survived leaving the check"
    );

    let events = "SELECT count(*) FROM supervisor_state_events";
    let before = number(pool, events).await;
    let held = of("pause over uncertain");
    sqlx::query(
        "UPDATE work_blocks SET closed_at_ms = 5, close_reason = 'resumed'
          WHERE kind = 'owner_pause' AND goal_id = ?",
    )
    .bind(&held)
    .execute(pool)
    .await
    .unwrap();
    let shown: String =
        sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
            .bind(&held)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(shown, "delivery_uncertain", "lifting a pause");
    assert_eq!(
        number(pool, events).await,
        before + 1,
        "the state history missed a change made through a block"
    );
}

/// Every object of the schema and every row of the tables the conversion changes.
async fn contents(path: &Path) -> Vec<String> {
    let pool = storage::connect_readonly(path).await.expect("readable");
    let mut rows: Vec<String> =
        sqlx::query_scalar("SELECT coalesce(sql, name) FROM sqlite_master ORDER BY type, name")
            .fetch_all(&pool)
            .await
            .unwrap();
    for sql in [
        "SELECT json_array(goal_id, run_state, state_detail, revision) FROM supervisor_goals ORDER BY goal_id",
        "SELECT json_array(request_id, state, run_id, provider_session_id) FROM supervisor_dispatches ORDER BY id",
        "SELECT json_array(goal_id, provider_session_id, generation) FROM supervisor_execution_bindings ORDER BY goal_id",
        "SELECT json_array(version) FROM _sqlx_migrations ORDER BY version",
    ] {
        rows.extend(
            sqlx::query_scalar::<_, String>(sql)
                .fetch_all(&pool)
                .await
                .unwrap(),
        );
    }
    storage::close_fully(&pool).await;
    rows
}

/// The old build kept "pause this session" and the stopped clocks of a run outside the goal.
#[tokio::test]
async fn work_core_converts_session_pauses_and_stopped_clocks() {
    let dir = tempfile::tempdir().unwrap();
    let cases = old_states::named();
    let path = stopped(dir.path(), &cases).await;
    let of = |name: &str| goal_id(cases.iter().position(|c| c.name == name).unwrap());
    let old = storage::connect_existing(&path).await.unwrap();
    for name in ["running", "owner pause of running", "completed"] {
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('supervisor_owned_pause:' || ?, '1')")
            .bind(of(name))
            .execute(&old)
            .await
            .unwrap();
    }
    for (lane, deadline) in [("stopped", -5_000), ("due", 7_000)] {
        sqlx::query(
            "INSERT INTO lane_oversight(lane_key, run, run_started_at_ms, last_progress_at_ms,
                                        deadline_at_ms) VALUES(?, 1, 1, 1, ?)",
        )
        .bind(lane)
        .bind(deadline)
        .execute(&old)
        .await
        .unwrap();
    }
    storage::close_fully(&old).await;

    let pool = storage::connect_for_hub(&path).await.expect("converted");

    for (name, pauses, shown) in [
        ("running", 1, "paused"),
        ("owner pause of running", 1, "paused"),
        ("completed", 0, "completed"),
    ] {
        let found: (i64, String) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM work_blocks b JOIN work_outbox o USING(notice_key)
                      WHERE b.goal_id = g.goal_id AND b.kind = 'owner_pause'
                        AND b.closed_at_ms IS NULL), run_state
               FROM supervisor_goals g WHERE goal_id = ?",
        )
        .bind(of(name))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(found, (pauses, shown.to_owned()), "{name}");
    }
    assert_eq!(
        number(
            &pool,
            "SELECT count(*) FROM hub_meta WHERE key LIKE 'supervisor_owned_pause:%'"
        )
        .await,
        0
    );
    let clocks: Vec<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT lane_key, deadline_at_ms, clocks_stopped_at_ms FROM lane_oversight
          WHERE lane_key IN ('due', 'stopped') ORDER BY lane_key",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        clocks,
        [
            ("due".to_owned(), Some(7_000), None),
            ("stopped".to_owned(), None, Some(5_000)),
        ]
    );
    storage::close_fully(&pool).await;
}

#[tokio::test]
async fn work_core_opener_beside_the_old_hub_is_refused_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = stopped(dir.path(), &old_states::named()).await;
    let old = contents(&path).await;

    let error = storage::connect(&path).await.expect_err("refused");

    assert_eq!(error.code(), Some(HUB_UPGRADE_PENDING), "{error}");
    assert_eq!(contents(&path).await, old);
    assert_eq!(newest(&path).await, BEFORE);
    assert!(!storage::work_core_backup(&path).exists());
}

#[tokio::test]
async fn work_core_opener_migrates_a_new_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.sqlite");

    let pool = storage::connect(&path).await.expect("new database");

    assert!(number(&pool, "SELECT count(*) FROM work_blocks").await == 0);
    storage::close_fully(&pool).await;
    assert!(!storage::upgrade_pending(&path).await.unwrap());
}

#[tokio::test]
async fn work_core_backup_holds_the_database_as_the_old_build_left_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = stopped(dir.path(), &old_states::named()).await;
    let old = contents(&path).await;
    // What a copy cut off half way leaves behind.
    let partial = dir.path().join("hub.sqlite.before-work-core.partial");
    std::fs::write(&partial, b"cut off").unwrap();

    let pool = storage::connect_for_hub(&path).await.expect("converted");
    storage::close_fully(&pool).await;
    // A later start keeps the first copy.
    let pool = storage::connect_for_hub(&path).await.expect("opened again");
    storage::close_fully(&pool).await;

    let copy = storage::work_core_backup(&path);
    assert_eq!(newest(&copy).await, BEFORE);
    assert_eq!(contents(&copy).await, old);
    assert!(!partial.exists());
    assert!(!storage::upgrade_pending(&path).await.unwrap());
}

/// The conversion is one transaction: cut off at its start, in its middle and at its end, the
/// database stays as it was and the next start converts it.
#[tokio::test]
async fn work_core_a_later_attempt_never_replaces_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = stopped(dir.path(), &old_states::named()).await;
    let run = |sql: &'static str| {
        let path = path.clone();
        async move {
            let pool = storage::connect_existing(&path).await.unwrap();
            sqlx::query(sql).execute(&pool).await.unwrap();
            storage::close_fully(&pool).await;
        }
    };
    run("CREATE TRIGGER cut BEFORE INSERT ON _sqlx_migrations BEGIN SELECT RAISE(ABORT, 'CUT'); END").await;
    storage::connect_for_hub(&path).await.expect_err("cut");
    let copy = storage::work_core_backup(&path);
    let first = contents(&copy).await;
    run("DROP TRIGGER cut").await;
    run("UPDATE supervisor_goals SET revision = revision + 1").await;

    let pool = storage::connect_for_hub(&path).await.expect("converted");
    storage::close_fully(&pool).await;

    assert_eq!(contents(&copy).await, first);
}

#[tokio::test]
async fn work_core_a_damaged_copy_stops_the_conversion() {
    let dir = tempfile::tempdir().unwrap();
    let path = stopped(dir.path(), &old_states::named()).await;
    let old = contents(&path).await;
    std::fs::write(storage::work_core_backup(&path), [7_u8; 4096]).unwrap();

    storage::connect_for_hub(&path)
        .await
        .expect_err("a damaged copy");

    assert_eq!(contents(&path).await, old);
}

#[tokio::test]
async fn work_core_interrupted_conversion_leaves_the_database_and_the_copy() {
    for (at, trigger) in [
        (
            "the backfill of observed goals",
            "CREATE TRIGGER cut BEFORE UPDATE ON supervisor_goals",
        ),
        (
            "the notices",
            "CREATE TRIGGER cut BEFORE UPDATE OF consumed_at ON supervisor_pending_wakes",
        ),
        (
            "the last statement",
            "CREATE TRIGGER cut BEFORE INSERT ON _sqlx_migrations",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = stopped(dir.path(), &old_states::named()).await;
        let pool = storage::connect_existing(&path).await.unwrap();
        sqlx::query(&format!("{trigger} BEGIN SELECT RAISE(ABORT, 'CUT'); END"))
            .execute(&pool)
            .await
            .unwrap();
        storage::close_fully(&pool).await;
        let old = contents(&path).await;

        let error = storage::connect_for_hub(&path).await.expect_err(at);

        assert!(error.to_string().contains("CUT"), "{at}: {error}");
        assert_eq!(contents(&path).await, old, "{at}");
        assert_eq!(
            contents(&storage::work_core_backup(&path)).await,
            old,
            "{at}"
        );
        let pool = storage::connect_existing(&path).await.unwrap();
        sqlx::query("DROP TRIGGER cut")
            .execute(&pool)
            .await
            .unwrap();
        storage::close_fully(&pool).await;
        let pool = storage::connect_for_hub(&path).await.expect(at);
        storage::close_fully(&pool).await;
        assert!(!storage::upgrade_pending(&path).await.unwrap(), "{at}");
    }
}

#[tokio::test]
async fn work_core_conversion_stops_before_any_change_when_the_copy_cannot_be_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = stopped(dir.path(), &old_states::named()).await;
    let old = contents(&path).await;
    // A directory where the copy is written: nothing can be written there, on any platform.
    let partial = dir.path().join("hub.sqlite.before-work-core.partial");
    std::fs::create_dir(&partial).unwrap();

    storage::connect_for_hub(&path).await.expect_err("no copy");

    assert_eq!(contents(&path).await, old);
    assert!(!storage::work_core_backup(&path).exists());
}

#[cfg(unix)]
#[tokio::test]
async fn work_core_conversion_stops_in_a_folder_that_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = stopped(dir.path(), &old_states::named()).await;
    let old = contents(&path).await;
    // The lock files exist, so only writing the copy or the database can fail.
    for suffix in [".open-lock", "-wal", "-shm"] {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.path().join(format!("hub.sqlite{suffix}")))
            .unwrap();
    }
    let mode = |bits| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(bits));
    mode(0o500).unwrap();
    // Permissions do not stop a process that may override them, as root may.
    if std::fs::File::create(dir.path().join("probe")).is_ok() {
        mode(0o700).unwrap();
        eprintln!("NOT RUN: this user writes into a read-only folder");
        return;
    }

    let opened = storage::connect_for_hub(&path).await;

    mode(0o700).unwrap();
    opened.expect_err("read-only folder");
    assert_eq!(contents(&path).await, old);
    assert!(!storage::work_core_backup(&path).exists());
}

#[tokio::test]
async fn work_core_two_openers_at_once_convert_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = stopped(dir.path(), &old_states::named()).await;

    let (first, second, beside) = tokio::join!(
        storage::connect_for_hub(&path),
        storage::connect_for_hub(&path),
        storage::connect(&path),
    );

    for pool in [first.expect("first"), second.expect("second")] {
        storage::close_fully(&pool).await;
    }
    match beside {
        Ok(pool) => storage::close_fully(&pool).await,
        Err(error) => assert_eq!(error.code(), Some(HUB_UPGRADE_PENDING), "{error}"),
    }
    assert_eq!(newest(&storage::work_core_backup(&path)).await, BEFORE);
    assert!(!storage::upgrade_pending(&path).await.unwrap());
}

/// A second process holding `<db>.owner` is what another hub looks like.
#[test]
fn work_core_another_owner_refuses_the_hub_start_until_it_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.sqlite");
    let other = std::fs::File::create(dir.path().join("hub.sqlite.owner")).unwrap();
    other.lock().unwrap();

    let error = storage::own(&path).expect_err("owned elsewhere");

    assert_eq!(error.code(), Some(HUB_UPGRADE_PENDING), "{error}");
    drop(other);
    storage::own(&path).expect("free");
    storage::own(&path).expect("still this process");
}

/// The environment variable that turns this test binary into a hub process opening one database.
const OPEN_IN_CHILD: &str = "WORK_CORE_OPEN_IN_CHILD";

/// What the child processes of the tests below run; on its own it has nothing to do.
#[tokio::test]
async fn work_core_child_opens() {
    let Some(path) = std::env::var_os(OPEN_IN_CHILD) else {
        return;
    };
    let pool = storage::connect_for_hub(Path::new(&path))
        .await
        .expect("child opens");
    storage::close_fully(&pool).await;
}

const CHILD: [&str; 2] = ["work_core_child_opens", "--exact"];

#[tokio::test]
async fn work_core_two_processes_opening_at_once_convert_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = stopped(dir.path(), &old_states::named()).await;
    let exe = std::env::current_exe().unwrap();
    let spawn = || {
        std::process::Command::new(&exe)
            .args(CHILD)
            .env(OPEN_IN_CHILD, &path)
            .spawn()
            .expect("child")
    };

    for mut child in [spawn(), spawn()] {
        assert!(child.wait().unwrap().success());
    }

    assert_eq!(newest(&storage::work_core_backup(&path)).await, BEFORE);
    assert!(!storage::upgrade_pending(&path).await.unwrap());
}

/// A file size limit stands in for a disk with no room left: the copy cannot be written whole.
#[cfg(unix)]
#[tokio::test]
async fn work_core_conversion_stops_when_there_is_no_room_for_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = stopped(dir.path(), &old_states::named()).await;
    let old = contents(&path).await;

    let child = std::process::Command::new("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 128; exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(CHILD)
        .env(OPEN_IN_CHILD, &path)
        .output()
        .expect("child");

    let said = String::from_utf8_lossy(&child.stdout);
    assert!(!child.status.success(), "{said}");
    assert!(said.contains("child opens"), "{said}");
    assert_eq!(contents(&path).await, old);
    assert!(!storage::work_core_backup(&path).exists());
}
