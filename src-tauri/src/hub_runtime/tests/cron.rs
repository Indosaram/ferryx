use super::*;

use crate::daemon::supervisor_lease_role::Role;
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
    due_job_pinned(path, id, Some(machine)).await;
}

async fn due_job_pinned(path: &std::path::Path, id: &str, machine: Option<&str>) {
    let (path, id, machine) = (path.to_owned(), id.to_owned(), machine.map(str::to_owned));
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

async fn pin_of(path: &std::path::Path, id: &str) -> Option<String> {
    let (path, id) = (path.to_owned(), id.to_owned());
    tokio::task::spawn_blocking(move || {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT)
            .unwrap();
        conn.query_row(
            "SELECT machine_id FROM scheduled_jobs WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    })
    .await
    .unwrap()
}

fn standby_under(holder: Option<&str>) -> Role {
    Role::Standby {
        holder_machine_id: holder.map(str::to_owned),
        holder_label: None,
        fence: holder.map(|_| 4),
    }
}

/// The scheduler settles unpinned jobs only for a relay-granted (fenced) lease. A fence-0
/// holder (what a missing or reset lease file starts as), no lease client, a standby (it
/// settles from the holder's copy when it merges) and a provisional role settle nothing.
#[test]
fn unpinned_jobs_wait_for_a_relay_confirmed_holder() {
    let here = Some("mach-s");
    assert_eq!(unpinned_owner(None, here), None);
    assert_eq!(unpinned_owner(Some(&Role::Holder { fence: 0 }), here), None);
    assert_eq!(
        unpinned_owner(Some(&Role::Holder { fence: 9 }), here).as_deref(),
        Some("mach-s")
    );
    assert_eq!(
        unpinned_owner(Some(&standby_under(Some("mach-pro"))), here),
        None
    );
    assert_eq!(unpinned_owner(Some(&standby_under(None)), here), None);
    assert_eq!(unpinned_owner(Some(&Role::Provisional), here), None);
    let unleased = Role::Unleased {
        reason: "LEASE_UNSUPPORTED".into(),
    };
    assert_eq!(unpinned_owner(Some(&unleased), here), None);
    assert_eq!(unpinned_owner(Some(&Role::Holder { fence: 9 }), None), None);
}

/// A former holder whose database still holds the Pro's jobs unpinned runs none of them, not
/// while its role is only provisional, not as an unfenced holder, and not on standby under the
/// Pro (the merge of the Pro's copy settles them).
#[tokio::test]
async fn a_stale_former_holder_runs_none_of_the_holders_jobs() {
    let (_dir, path, pool) = hub_db().await;
    due_job_pinned(&path, "pro-job", None).await;
    let former = Pinning::of(Some("mach-s"));

    assert!(settle_unpinned_for(&pool, &former, Some(&Role::Provisional)).await);
    let started = run_pass(&pool, &former, &CronLanes::default())
        .await
        .unwrap();
    assert!(started.is_empty());
    assert_eq!(pin_of(&path, "pro-job").await, None);

    assert!(settle_unpinned_for(&pool, &former, Some(&Role::Holder { fence: 0 })).await);
    let confirmed = standby_under(Some("mach-pro"));
    assert!(settle_unpinned_for(&pool, &former, Some(&confirmed)).await);
    assert_eq!(pin_of(&path, "pro-job").await, None);
    let started = run_pass(&pool, &former, &CronLanes::default())
        .await
        .unwrap();
    assert!(started.is_empty());
    assert!(run_statuses(&path, "pro-job").await.is_empty());
}

/// `hub stop` (the lease released: standby with no holder), an upgrade that reopens the
/// database, then `hub start` (the relay grants the lease): the Pro keeps and runs all its
/// jobs, the pinned one and the one from before pinning; none is pinned to `unknown`.
#[tokio::test]
async fn stop_upgrade_start_keeps_the_pros_jobs_on_the_pro() {
    let (_dir, path, pool) = hub_db().await;
    due_job(&path, "pinned", "mach-pro").await;
    due_job_pinned(&path, "legacy", None).await;
    ferryx_hub::control::mark_stopped(&pool).await.unwrap();
    let pro = Pinning::of(Some("mach-pro"));
    let released = standby_under(None);
    assert!(settle_unpinned_for(&pool, &pro, Some(&released)).await);
    assert!(run_pass(&pool, &pro, &CronLanes::default()).await.is_none());

    ferryx_hub::cron_pin::settle_opened(&pool, None, &pro)
        .await
        .unwrap();
    assert!(settle_unpinned_for(&pool, &pro, Some(&released)).await);
    assert_eq!(pin_of(&path, "legacy").await, None, "not pinned to unknown");

    ferryx_hub::control::clear_stopped(&pool).await.unwrap();
    assert!(!settle_unpinned_for(&pool, &pro, Some(&Role::Holder { fence: 5 })).await);
    assert_eq!(pin_of(&path, "legacy").await.as_deref(), Some("mach-pro"));
    assert_eq!(pin_of(&path, "pinned").await.as_deref(), Some("mach-pro"));
    let started = run_pass(&pool, &pro, &CronLanes::default()).await.unwrap();
    assert_eq!(started.len(), 2);
    for run in started {
        run.await.unwrap();
    }
    assert_eq!(run_statuses(&path, "legacy").await, ["succeeded"]);
    assert_eq!(run_statuses(&path, "pinned").await, ["succeeded"]);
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

/// A re-pinned job's first run on its new machine waits out two checkpoint publishes (one by
/// the holder, one pull by the standby) plus a margin.
#[test]
fn a_re_pin_waits_out_a_publish_and_a_pull() {
    assert!(
        ferryx_hub::cron_pin::DEFINITION_PROPAGATION
            > 2 * crate::supervisor_checkpoint::PUBLISH_EVERY
    );
}
