use super::*;

use ferryx_hub::cron_pin::Pinning;

/// A hub database in a temp dir; rows are written and read beside the pool with rusqlite.
async fn hub_db() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    ferryx_hub::goals::SqlitePool,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.sqlite");
    let pool = ferryx_hub::storage::connect(&path).await.unwrap();
    (dir, path, pool)
}

async fn due_job(path: &std::path::Path, id: &str, machine: &str) {
    let (path, id, machine) = (path.to_owned(), id.to_owned(), machine.to_owned());
    tokio::task::spawn_blocking(move || {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT).unwrap();
        conn.execute(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json, machine_id)
             VALUES(?1, 'every 1h', '{\"script\":\"exit 0\",\"no_agent\":true}', 1,
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 second'), '[]', ?2)",
            rusqlite::params![id, machine],
        )
        .unwrap();
    })
    .await
    .unwrap();
}

async fn run_statuses(path: &std::path::Path, id: &str) -> Vec<String> {
    let (path, id) = (path.to_owned(), id.to_owned());
    tokio::task::spawn_blocking(move || {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT)
            .unwrap();
        let mut statement = conn
            .prepare("SELECT status FROM cron_runs WHERE job_id = ?1 ORDER BY started_at")
            .unwrap();
        let statuses = statement
            .query_map([id], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<String>, _>>()
            .unwrap();
        statuses
    })
    .await
    .unwrap()
}

/// A standby's start runs no generation but starts its cron scheduler; the holder starts it
/// the same way.
#[tokio::test]
async fn cron_starts_on_a_standby_and_on_the_holder() {
    for holder in [false, true] {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::control::clear_stopped(&pool).await.unwrap();
        let effects = CountingEffects::new();
        let (launch, _) = test_launch(pool, HubConfig::default(), &effects);

        let (_, (_, running)) = start_opened_with(launch, holder).await;

        assert_eq!(running.lock().await.is_some(), holder);
        let crons = effects.crons.lock().unwrap().len();
        assert_eq!(crons, 1, "the scheduler starts once (holder: {holder})");
        set_lease_gate(None);
    }
}

/// The scheduler of a standby runs the job pinned to it and leaves the one pinned to another
/// machine alone. Nothing in the pass reads the lease.
#[tokio::test]
async fn a_standby_runs_its_own_job_and_skips_another_machines() {
    let (_dir, path, pool) = hub_db().await;
    due_job(&path, "mine", "mach-standby").await;
    due_job(&path, "theirs", "mach-holder").await;
    let lease = FakeLease::new(false, false);
    assert!(!lease.allows_hub(), "this machine stands by");

    let started = run_pass(
        &pool,
        &Pinning::of(Some("mach-standby")),
        &CronLanes::default(),
    )
    .await
    .expect("a hub the owner never stopped runs cron");
    assert_eq!(started.len(), 1);
    for run in started {
        run.await.unwrap();
    }

    assert_eq!(run_statuses(&path, "mine").await, ["succeeded"]);
    assert!(run_statuses(&path, "theirs").await.is_empty());
}

/// An owner-stopped hub claims nothing; `hub start` lets the next pass run the job.
#[tokio::test]
async fn an_owner_stopped_hub_runs_no_cron() {
    let (_dir, path, pool) = hub_db().await;
    due_job(&path, "mine", "mach-a").await;
    ferryx_hub::control::mark_stopped(&pool).await.unwrap();
    let here = Pinning::of(Some("mach-a"));

    assert!(run_pass(&pool, &here, &CronLanes::default())
        .await
        .is_none());
    assert!(run_statuses(&path, "mine").await.is_empty());

    ferryx_hub::control::clear_stopped(&pool).await.unwrap();
    let started = run_pass(&pool, &here, &CronLanes::default()).await.unwrap();
    for run in started {
        run.await.unwrap();
    }
    assert_eq!(run_statuses(&path, "mine").await, ["succeeded"]);
}
