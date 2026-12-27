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
    assert_eq!(unpinned_owner(None, here, false), None);
    assert_eq!(
        unpinned_owner(Some(&Role::Holder { fence: 0 }), here, false),
        None
    );
    assert_eq!(
        unpinned_owner(Some(&Role::Holder { fence: 9 }), here, false).as_deref(),
        Some("mach-s")
    );
    assert_eq!(
        unpinned_owner(Some(&standby_under(Some("mach-pro"))), here, false),
        None
    );
    assert_eq!(
        unpinned_owner(Some(&standby_under(None)), here, false),
        None
    );
    assert_eq!(unpinned_owner(Some(&Role::Provisional), here, false), None);
    let unleased = Role::Unleased {
        reason: "LEASE_UNSUPPORTED".into(),
    };
    assert_eq!(unpinned_owner(Some(&unleased), here, false), None);
    assert_eq!(
        unpinned_owner(Some(&Role::Holder { fence: 9 }), None, false),
        None
    );
}

/// A former holder whose database still holds the Pro's jobs unpinned runs none of them, not
/// while its role is only provisional, not as an unfenced holder, and not on standby under the
/// Pro (the merge of the Pro's copy settles them).
#[tokio::test]
async fn a_stale_former_holder_runs_none_of_the_holders_jobs() {
    let (_dir, path, pool) = hub_db().await;
    due_job_pinned(&path, "pro-job", None).await;
    let former = Pinning::of(Some("mach-s"));

    assert!(settle_unpinned_for(&pool, &former, Some(&Role::Provisional), false).await);
    let started = run_pass(&pool, &former, &CronLanes::default())
        .await
        .unwrap();
    assert!(started.is_empty());
    assert_eq!(pin_of(&path, "pro-job").await, None);

    assert!(settle_unpinned_for(&pool, &former, Some(&Role::Holder { fence: 0 }), false).await);
    let confirmed = standby_under(Some("mach-pro"));
    assert!(settle_unpinned_for(&pool, &former, Some(&confirmed), false).await);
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
    assert!(settle_unpinned_for(&pool, &pro, Some(&released), false).await);
    assert!(run_pass(&pool, &pro, &CronLanes::default()).await.is_none());

    ferryx_hub::cron_pin::settle_opened(&pool, None, &pro)
        .await
        .unwrap();
    assert!(settle_unpinned_for(&pool, &pro, Some(&released), false).await);
    assert_eq!(pin_of(&path, "legacy").await, None, "not pinned to unknown");

    ferryx_hub::control::clear_stopped(&pool).await.unwrap();
    assert!(!settle_unpinned_for(&pool, &pro, Some(&Role::Holder { fence: 5 }), false).await);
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

/// A relay that never arbitrates the lease leaves the machine a fence-0 holder for good: once
/// a relay session said so, its unpinned jobs are its own and run; before any relay answer
/// they still wait.
#[tokio::test]
async fn a_relay_without_lease_support_settles_unpinned_jobs_here() {
    assert_eq!(
        next_relay_lease(RELAY_LEASE_UNKNOWN, None),
        RELAY_LEASE_UNKNOWN
    );
    assert_eq!(
        next_relay_lease(RELAY_LEASE_UNKNOWN, Some(false)),
        RELAY_LEASE_UNSUPPORTED
    );
    assert_eq!(
        next_relay_lease(RELAY_LEASE_UNSUPPORTED, None),
        RELAY_LEASE_UNSUPPORTED,
        "a closed session changes nothing"
    );
    assert_eq!(
        next_relay_lease(RELAY_LEASE_UNSUPPORTED, Some(true)),
        RELAY_LEASE_CAPABLE
    );

    let (_dir, path, pool) = hub_db().await;
    due_job_pinned(&path, "legacy", None).await;
    let here = Pinning::of(Some("mach-a"));
    let unconfirmed = Role::Holder { fence: 0 };
    assert!(settle_unpinned_for(&pool, &here, Some(&unconfirmed), false).await);
    assert_eq!(pin_of(&path, "legacy").await, None, "no relay answer yet");
    assert!(!settle_unpinned_for(&pool, &here, Some(&unconfirmed), true).await);
    assert_eq!(pin_of(&path, "legacy").await.as_deref(), Some("mach-a"));
    let started = run_pass(&pool, &here, &CronLanes::default()).await.unwrap();
    assert_eq!(started.len(), 1, "the job runs here");
    for run in started {
        run.await.unwrap();
    }
    ferryx_hub::storage::close_fully(&pool).await;
}

fn facts<'a>(machine: Option<&'a str>, role: Option<&'a Role>) -> LeaseFacts<'a> {
    LeaseFacts {
        machine,
        role,
        without_lease: false,
        single_machine: false,
    }
}

/// A machine without an account (or no arbitration) is never refused a definition write nor
/// held, whatever the relay says; a standby, and an unconfirmed holder of a larger account,
/// are refused; a provisional or unconfirmed holder alone in its account writes.
#[test]
fn only_a_machine_another_may_fork_is_refused_definition_writes() {
    let standby = standby_under(Some("mach-h"));
    for role in [
        Some(&standby),
        Some(&Role::Provisional),
        Some(&Role::Holder { fence: 0 }),
        None,
    ] {
        assert_eq!(definition_refusal_for(&facts(None, role)), None);
        assert_eq!(claim_hold_for(&facts(None, role), false), None);
    }
    let here = Some("mach-a");
    assert_eq!(definition_refusal_for(&facts(here, None)), None);
    assert_eq!(
        definition_refusal_for(&facts(here, Some(&Role::Holder { fence: 4 }))),
        None
    );
    assert_eq!(
        definition_refusal_for(&facts(here, Some(&standby))),
        Some(ferryx_hub::cron_pin::STANDBY_DEFINITION_REFUSAL)
    );
    for role in [Role::Provisional, Role::Holder { fence: 0 }] {
        assert_eq!(
            definition_refusal_for(&facts(here, Some(&role))),
            Some(ferryx_hub::cron_pin::UNCONFIRMED_DEFINITION_REFUSAL)
        );
        let alone = LeaseFacts {
            single_machine: true,
            ..facts(here, Some(&role))
        };
        assert_eq!(definition_refusal_for(&alone), None, "{role:?} alone");
        let no_lease = LeaseFacts {
            without_lease: true,
            ..facts(here, Some(&role))
        };
        assert_eq!(definition_refusal_for(&no_lease), None);
    }
}

/// The hold exists only where a re-pin away may have been missed: a standby (or unleased
/// machine) and an unconfirmed holder wait; a provisional holder, the fenced holder, a machine
/// whose relay never arbitrates and an account-less machine claim at once. A fresh merge lifts
/// it, and it never outlasts one propagation window: then the machine runs its own jobs and
/// reports its definitions as possibly stale.
#[test]
fn the_claim_hold_is_narrow_and_bounded() {
    let here = Some("mach-a");
    let standby = standby_under(Some("mach-h"));
    let unleased = Role::Unleased {
        reason: "LEASE_UNSUPPORTED".into(),
    };
    assert_eq!(
        claim_hold_for(&facts(here, Some(&standby)), false),
        Some(HOLD_FOR_CHECKPOINT)
    );
    assert_eq!(
        claim_hold_for(&facts(here, Some(&unleased)), false),
        Some(HOLD_FOR_CHECKPOINT)
    );
    assert_eq!(
        claim_hold_for(&facts(here, Some(&Role::Holder { fence: 0 })), false),
        Some(HOLD_FOR_RELAY)
    );
    assert_eq!(claim_hold_for(&facts(here, Some(&standby)), true), None);
    assert_eq!(
        claim_hold_for(&facts(here, Some(&Role::Provisional)), false),
        None
    );
    assert_eq!(
        claim_hold_for(&facts(here, Some(&Role::Holder { fence: 2 })), false),
        None
    );
    let no_lease = LeaseFacts {
        without_lease: true,
        ..facts(here, Some(&Role::Holder { fence: 0 }))
    };
    assert_eq!(claim_hold_for(&no_lease, false), None);

    // No merge ever arrives (holder unpaired or gone): the hold ends after one window.
    let window = ferryx_hub::cron_pin::DEFINITION_PROPAGATION;
    let t0 = std::time::Instant::now();
    let mut hold = HoldClock::armed(t0);
    let waiting = facts(here, Some(&standby));
    assert_eq!(
        hold.state(&waiting, t0),
        ClaimState::Hold(HOLD_FOR_CHECKPOINT, window)
    );
    let stale = hold.state(&waiting, t0 + window);
    assert_eq!(stale, ClaimState::Stale(HOLD_FOR_CHECKPOINT, None));
    assert!(stale
        .stale_text()
        .unwrap()
        .contains("may also run on its new machine"));
    // A re-arm (lost session, sleep) holds again, bounded again; a fresh merge lifts it.
    hold.rearm(t0 + window);
    assert!(matches!(
        hold.state(&waiting, t0 + window),
        ClaimState::Hold(..)
    ));
    hold.mark_current(t0 + window);
    assert_eq!(hold.state(&waiting, t0 + window), ClaimState::Claim);
    assert_eq!(
        HoldClock::armed(t0).state(&facts(None, Some(&standby)), t0),
        ClaimState::Claim
    );

    let now = std::time::SystemTime::now();
    assert!(fresh_checkpoint(Some(now - window), now));
    assert!(!fresh_checkpoint(
        Some(now - window - std::time::Duration::from_secs(1)),
        now
    ));
    assert!(
        fresh_checkpoint(Some(now + window), now),
        "a holder clock ahead"
    );
    assert!(!fresh_checkpoint(None, now));
}

/// A sleep (the wall clock running ahead of the monotonic one) longer than one propagation
/// window re-arms the hold; a short one does not. The relay's no-lease answer of an earlier
/// boot holds until this boot's relay answers.
#[test]
fn a_long_sleep_re_arms_and_a_no_lease_answer_survives_a_boot() {
    let window = ferryx_hub::cron_pin::DEFINITION_PROPAGATION;
    let minute = std::time::Duration::from_secs(60);
    assert!(slept_past_propagation(minute, minute + window + minute));
    assert!(!slept_past_propagation(minute, minute + window));
    assert!(!slept_past_propagation(window * 3, window * 3));

    assert_eq!(
        seeded_relay_lease(RELAY_LEASE_UNKNOWN, Some(false)),
        RELAY_LEASE_UNSUPPORTED
    );
    assert_eq!(
        seeded_relay_lease(RELAY_LEASE_UNKNOWN, None),
        RELAY_LEASE_UNKNOWN
    );
    assert_eq!(
        seeded_relay_lease(RELAY_LEASE_CAPABLE, Some(false)),
        RELAY_LEASE_CAPABLE,
        "this boot's answer wins"
    );
}

/// A fixed lease role on the test's thread.
struct FixedRole(Role);

#[async_trait]
impl LeaseGate for FixedRole {
    fn allows_hub(&self) -> bool {
        self.0.runs_hub()
    }

    fn current_role(&self) -> Role {
        self.0.clone()
    }

    async fn try_acquire(&self) -> Option<Role> {
        Some(self.0.clone())
    }
}

async fn defined_at(path: &std::path::Path, id: &str) -> Option<String> {
    let (path, id) = (path.to_owned(), id.to_owned());
    tokio::task::spawn_blocking(move || {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT)
            .unwrap();
        conn.query_row(
            "SELECT defined_at FROM scheduled_jobs WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    })
    .await
    .unwrap()
}

/// `ferryx hub cron model` is written by the daemon (`cron_model` on control.sock), whose lease
/// role decides: a standby, a provisional and an unconfirmed holder write nothing (no
/// `defined_at` bump that could win a merge); the confirmed holder writes.
#[tokio::test]
async fn only_a_confirmed_holder_writes_a_cron_model_edit() {
    let (_dir, path, pool) = hub_db().await;
    due_job(&path, "nightly", "mach-a").await;
    ferryx_hub::cron_pin::install(Pinning::of(Some("mach-a")));
    ferryx_hub::cron_pin::install_definition_gate(Some(Arc::new(definition_refusal_now)));
    let refused = [
        (
            standby_under(Some("mach-h")),
            ferryx_hub::cron_pin::STANDBY_DEFINITION_REFUSAL,
        ),
        (
            Role::Holder { fence: 0 },
            ferryx_hub::cron_pin::UNCONFIRMED_DEFINITION_REFUSAL,
        ),
    ];
    for (role, refusal) in refused {
        set_lease_gate(Some(Arc::new(FixedRole(role))));
        let reply = cron_model_reply(&pool, "nightly", Some("p/model")).await;
        assert_eq!(reply["status"], "failed", "{reply}");
        assert!(
            reply["error"].as_str().unwrap().contains(refusal),
            "{reply}"
        );
        assert_eq!(
            defined_at(&path, "nightly").await,
            None,
            "nothing was written"
        );
    }
    // With no relay client, a provisional boot is the last holder of a one-machine account.
    for role in [Role::Provisional, Role::Holder { fence: 7 }] {
        set_lease_gate(Some(Arc::new(FixedRole(role))));
        let reply = cron_model_reply(&pool, "nightly", Some("p/model")).await;
        assert_eq!(reply["status"], "ok", "{reply}");
        assert!(defined_at(&path, "nightly").await.is_some());
    }
    set_lease_gate(None);
    ferryx_hub::cron_pin::install(Pinning::default());
    ferryx_hub::storage::close_fully(&pool).await;
}

/// One fresh merge, then every pull fails (the holder's link is down): the definitions stop
/// being current one window after that checkpoint, the bounded hold comes back, and past it
/// the machine runs its jobs with `hub status` naming how old its definitions are.
#[test]
fn definitions_age_out_when_pulls_fail_after_one_fresh_merge() {
    let window = ferryx_hub::cron_pin::DEFINITION_PROPAGATION;
    let standby = standby_under(Some("mach-h"));
    let waiting = facts(Some("mach-a"), Some(&standby));
    let t0 = std::time::Instant::now();
    let mut hold = HoldClock::armed(t0);
    hold.mark_current(t0);
    assert_eq!(hold.state(&waiting, t0 + window / 2), ClaimState::Claim);
    assert_eq!(
        hold.state(&waiting, t0 + window),
        ClaimState::Hold(HOLD_FOR_CHECKPOINT, window),
        "no pull since: the hold is back"
    );
    let stale = hold.state(&waiting, t0 + window * 2);
    assert_eq!(
        stale,
        ClaimState::Stale(HOLD_FOR_CHECKPOINT, Some(window * 2))
    );
    let text = stale.stale_text().unwrap();
    assert!(
        text.contains(&format!("{} min old", (window * 2).as_secs() / 60)),
        "{text}"
    );
    // A later fresh merge makes them current again.
    hold.mark_current(t0 + window * 2);
    assert_eq!(hold.state(&waiting, t0 + window * 2), ClaimState::Claim);
}

/// With no lease client yet (the relay unreachable at boot) the one-machine count comes from
/// the provisional role, which such a boot only takes for the last holder of a one-machine
/// account; with a client, from its stored count.
#[test]
fn a_provisional_boot_without_a_relay_client_counts_one_machine() {
    let standby = standby_under(None);
    assert!(single_machine(None, Some(&Role::Provisional)));
    assert!(!single_machine(None, Some(&standby)));
    assert!(single_machine(Some(Some(1)), Some(&Role::Provisional)));
    assert!(!single_machine(Some(Some(2)), Some(&Role::Provisional)));
    assert!(!single_machine(Some(None), Some(&Role::Provisional)));
    let provisional = LeaseFacts {
        single_machine: single_machine(None, Some(&Role::Provisional)),
        ..facts(Some("mach-a"), Some(&Role::Provisional))
    };
    assert_eq!(definition_refusal_for(&provisional), None);
}

fn run_status_of(path: &std::path::Path, job_id: &str) -> String {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT)
        .unwrap();
    conn.query_row(
        "SELECT status FROM cron_runs WHERE job_id = ?1 ORDER BY started_at DESC LIMIT 1",
        [job_id],
        |row| row.get(0),
    )
    .unwrap()
}

fn next_run_of(path: &std::path::Path, job_id: &str) -> Option<String> {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT)
        .unwrap();
    conn.query_row(
        "SELECT next_run_at FROM scheduled_jobs WHERE id = ?1",
        [job_id],
        |row| row.get(0),
    )
    .unwrap()
}

/// The row of a run this process started for the job `started`.
fn insert_started_run(path: &std::path::Path) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute(
            "INSERT INTO cron_runs(id, job_id, status, started_at, owner_pid) \
             VALUES('started', 'started', 'running', '2026-12-26T00:00:00Z', ?1)",
            [std::process::id()],
        )
        .unwrap();
}

/// Runs `test` on a thread of its own: a commit or an exit ends the cron of its thread for
/// good.
fn on_own_thread<F: std::future::Future<Output = ()>>(test: impl FnOnce() -> F + Send + 'static) {
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test());
    })
    .join()
    .unwrap();
}

/// Retires a drained daemon and returns the statuses of `jobs` at the moment it exits.
async fn statuses_at_exit(path: &std::path::Path, jobs: &[&'static str]) -> Vec<String> {
    let runtime_dir = tempfile::tempdir().unwrap();
    let manager =
        crate::daemon::handover::HandoverManager::new(runtime_dir.path().join("daemon.sock"));
    let (exited, exit) = tokio::sync::oneshot::channel();
    let exited = std::sync::Mutex::new(Some(exited));
    let (path, jobs) = (path.to_owned(), jobs.to_vec());
    manager.set_retirement_action(move || {
        if let Some(exited) = exited.lock().unwrap().take() {
            let statuses = jobs.iter().map(|job| run_status_of(&path, job)).collect();
            let _ = exited.send(statuses);
        }
    });
    manager.retire();
    tokio::time::timeout(std::time::Duration::from_secs(30), exit)
        .await
        .expect("the drained daemon exits")
        .unwrap()
}

/// A daemon that drains after its commit lets a started job go on, and records it once the
/// last retained session is gone and the process exits.
#[test]
fn a_draining_daemon_records_its_started_runs_before_it_exits() {
    on_own_thread(|| async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_started_run(&path);
        slot_set(&CRON_POOL, Some(pool));
        cron_runs().open();
        let running = cron_runs().start(|ended| ended.wait());

        HUB_TASKS.retire();
        hand_over_cron(false).await;
        assert!(!running.is_finished());
        assert_eq!(run_status_of(&path, "started"), "running");

        assert_eq!(statuses_at_exit(&path, &["started"]).await, ["failed"]);
        running.await.unwrap();
    });
}

/// A database that stays busy past the commit answer does not cost the claim its occurrence:
/// the daemon exits only after the claim is given back.
#[test]
fn a_daemon_exits_only_after_a_slow_rollback_of_its_claims() {
    on_own_thread(|| async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        due_job(&path, "slow-rollback", "mach-a").await;
        slot_set(&CRON_POOL, Some(pool.clone()));
        cron_runs().open();
        let _held = Arc::clone(&cron_lanes().fast)
            .acquire_many_owned(8)
            .await
            .unwrap();
        let pinning = Pinning::of(Some("mach-a"));
        let started = run_pass(&pool, &pinning, cron_lanes()).await.unwrap();
        assert_eq!(started.len(), 1);

        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        HUB_TASKS.retire();
        // Nothing but the wait of the commit answer can end here, so its clock may jump.
        tokio::time::pause();
        hand_over_cron(true).await;
        tokio::time::resume();
        assert_eq!(run_status_of(&path, "slow-rollback"), "running");

        let release = async { writer.execute_batch("COMMIT").unwrap() };
        let (statuses, ()) = tokio::join!(statuses_at_exit(&path, &["slow-rollback"]), release);
        assert_eq!(statuses, ["rolled_back"]);
        assert!(next_run_of(&path, "slow-rollback").is_some());
    });
}

/// The commit request itself settles cron before it is answered: the successor's scheduler
/// starts on that answer.
#[cfg(unix)]
#[test]
fn a_commit_is_answered_after_its_cron_claims_are_settled() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    on_own_thread(|| async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        due_job(&path, "committed", "mach-a").await;
        insert_started_run(&path);
        slot_set(&CRON_POOL, Some(pool.clone()));
        cron_runs().open();
        let running = cron_runs().start(|ended| ended.wait());
        let _held = Arc::clone(&cron_lanes().fast)
            .acquire_many_owned(8)
            .await
            .unwrap();
        let pinning = Pinning::of(Some("mach-a"));
        let started = run_pass(&pool, &pinning, cron_lanes()).await.unwrap();
        assert_eq!(started.len(), 1);

        let server = Arc::new(DaemonServer::new_with_paths(
            Some(dir.path().join("config.json")),
            Some(dir.path().join("auth.json")),
        ));
        let manager = &server.handover_manager;
        manager.force_prepared_for_test(dir.path().join("legacy.sock"));
        manager.set_retirement_action(|| {});
        // The commit callback runs on a worker, where it cannot reach this thread's hub.
        HUB_TASKS.retire();

        let (client, daemon) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(Arc::clone(&server).handle_client(daemon));
        let (answers, mut requests) = tokio::io::split(client);
        let commit = DaemonRequest::CommitHandover {
            legacy_socket_path: None,
        };
        let mut line = serde_json::to_string(&commit).unwrap();
        line.push('\n');
        requests.write_all(line.as_bytes()).await.unwrap();
        let mut answer = String::new();
        tokio::io::BufReader::new(answers)
            .read_line(&mut answer)
            .await
            .unwrap();

        assert_eq!(run_status_of(&path, "committed"), "rolled_back");
        assert_eq!(run_status_of(&path, "started"), "failed");
        let answer: DaemonResponse = serde_json::from_str(answer.trim()).unwrap();
        assert!(matches!(answer, DaemonResponse::CommitHandoverOk));
        running.await.unwrap();
        serving.abort();
    });
}
