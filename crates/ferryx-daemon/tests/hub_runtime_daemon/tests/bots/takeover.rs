//! No machine records an older copy of a bot as its newest state, wherever its takeover of the bot
//! was cut short. Each case ends by hosting the bot on a machine with an empty disk and reading
//! which state it runs.
use super::*;
use crate::account::supervisor_lease::{GRACE_SECS, TTL_SECS};
use crate::hub_runtime::lifecycle::{die_for_test, TakeoverStop, TAKEOVER_STOP};

const LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// The longest a takeover may take as a whole, however often it talks to the relay.
const TAKEOVER_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

/// Whether `reached` ends within [`TAKEOVER_LIMIT`] and no [`LIMIT`] passes without a call of
/// either machine: a takeover on a loaded host is slow, but each call shows it goes on.
async fn before_silence(
    reached: impl std::future::Future<Output = ()>,
    mut a: tokio::sync::watch::Receiver<usize>,
    mut b: tokio::sync::watch::Receiver<usize>,
) -> bool {
    let watched = async {
        tokio::pin!(reached);
        loop {
            let step = async {
                tokio::select! {
                    biased;
                    () = &mut reached => true,
                    _ = a.changed() => false,
                    _ = b.changed() => false,
                }
            };
            match tokio::time::timeout(LIMIT, step).await {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return false,
            }
        }
    };
    tokio::time::timeout(TAKEOVER_LIMIT, watched)
        .await
        .unwrap_or(false)
}

/// Stops the next takeover at `at`.
fn stop_takeover(at: &'static str) -> Arc<TakeoverStop> {
    let stop = Arc::new(TakeoverStop {
        at,
        reached: tokio::sync::Notify::new(),
        go_on: tokio::sync::Notify::new(),
    });
    TAKEOVER_STOP.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&stop)));
    stop
}

impl Leased {
    fn a_home(&self) -> std::path::PathBuf {
        self.machine.home.path().to_owned()
    }

    /// A machine that reaches A's disk.
    fn a_disk(&self) -> Arc<Disks> {
        Arc::new(Disks(vec![("owned-machine", self.a_home())]))
    }

    /// A ran `work` last and gave it up. With `copy_on_b`, B ran it before that and has that older
    /// copy; B is this process from here on. Returns the checkpoint A ended with.
    async fn hand_over_to(&self, b: &std::path::Path, copy_on_b: bool) -> String {
        self.create("work").await;
        self.create("ops").await;
        if copy_on_b {
            self.become_machine(&self.other, b, self.a_disk()).await;
            self.host("work").await.unwrap();
            mark_as(&work_database(b), "machine B");
            let from_b = Disks(vec![("second-machine", b.to_owned())]);
            self.become_machine(&self.relay, &self.a_home(), Arc::new(from_b))
                .await;
        }
        self.host("work").await.unwrap();
        mark_as_a(&work_database(&self.a_home()));
        self.become_machine(&self.other, b, self.a_disk()).await;
        let released = self.relay.released.lock();
        let last = released.last().expect("A released the bot");
        last.checkpoint_id.clone().expect("a final checkpoint")
    }

    /// Hosts `work`, whose takeover stops at `stop`.
    async fn host_until(&self, stop: &TakeoverStop) {
        let start = std::time::Instant::now();
        let (a_calls, b_calls) = (self.relay.called(), self.other.called());
        let mut early = None;
        let reached = async {
            tokio::select! {
                () = stop.reached.notified() => return,
                answer = self.ask(json!({"action": "host", "supervisorId": "work"})) => match answer {
                    // The daemon stopped waiting for a takeover that still runs.
                    Ok(answer) if answer["reason"]["code"] == "SUPERVISOR_HUB_STARTING" => {
                        early = Some((start.elapsed(), answer));
                    }
                    answer => panic!("the takeover did not stop: {answer:?}"),
                },
            }
            stop.reached.notified().await;
        };
        if !before_silence(reached, a_calls, b_calls).await {
            let state = self.takeover_state(start);
            panic!(
                "the takeover did not reach '{}' in {:?}; early answer: {early:?}; {state}",
                stop.at,
                start.elapsed()
            );
        }
    }

    /// How far the takeover of `work` came since `start`: which step it is at, and in the relay's
    /// calls when each step before it ended.
    fn takeover_state(&self, start: std::time::Instant) -> String {
        let lease = lease_handle().map(|handle| (handle.state().role(), handle.current_fence()));
        // The slot is locked while a generation starts.
        let hub = supervisor_view().map(|(hub, running)| {
            let slot = running.try_lock().map(|slot| slot.is_some()).ok();
            (hub.pool.is_closed(), slot)
        });
        let home = crate::hub_runtime::bots::home().unwrap();
        let staged = staged_database(&work_database(&home)).unwrap();
        let staged = std::fs::metadata(staged).map(|file| file.len());
        let state = cp::shared();
        format!(
            "hosted {:?}, lease (role, fence) {lease:?}, hub (pool closed, runs or None if locked) \
             {hub:?}, followed {:?}, takeover {:?}, import owed {:?}, staged bytes {staged:?}, \
             problem {:?}, block {:?}, A's calls:{}\nB's calls:{}",
            hosted_state(),
            *lease_followed().borrow(),
            state.takeover(),
            state.pending_import(),
            state.takeover_problem(),
            state.explained_block().map(|block| block.to_string()),
            self.relay.calls_since(start),
            self.other.calls_since(start),
        )
    }

    /// The daemon starts again on the disk under `home` and runs `work`.
    async fn start_again(&self, home: &std::path::Path) {
        use crate::hub_runtime::{bots, lifecycle};
        lifecycle::seed_local_checkpoint_for_boot_in(
            Some(home.to_owned()),
            Some(home.join("data")),
        )
        .await;
        assert_eq!(hosted_state(), HostedBot::Bot(bot("work")));
        let bot_home = ferryx_hub::supervisor_home::supervisor_home_in(home, &bot("work"));
        let config = HubConfig::load_for(&bot_home, &bot("work")).unwrap();
        let open = bots::open(
            Arc::clone(&self.machine.server) as Arc<dyn ferryx_hub_runtime::HubDaemonHost>,
            config,
        );
        within("the hub opens after a restart", open).await.unwrap();
        let mut followed = lifecycle::lease_followed().subscribe();
        let _ = tokio::time::timeout(LIMIT, followed.wait_for(|followed| followed.is_some()))
            .await
            .expect("the hub acts on its lease")
            .unwrap();
        let (_, running) = supervisor_view().expect("the hub is open");
        assert!(running.lock().await.is_some(), "the hub runs");
    }

    /// Hosts `work` on a machine with an empty disk after B gave it up, and returns whose state it
    /// runs and why it does not run the last one.
    async fn next_machine_runs(&self, b: &std::path::Path) -> (Option<String>, Value) {
        let home = tempfile::tempdir().unwrap();
        let disks = Disks(vec![
            ("second-machine", b.to_owned()),
            ("owned-machine", self.a_home()),
        ]);
        self.become_machine(&self.relay, home.path(), Arc::new(disks))
            .await;
        let hosted = self.host("work").await.unwrap();
        assert_eq!(hosted["holder"]["machineId"], "owned-machine", "{hosted}");
        let ran = ran_on(home.path());
        // Its hub still runs on that disk.
        self.ask(json!({"action": "unhost"})).await.unwrap();
        (ran, hosted["reason"].clone())
    }

    /// B's release of `work`, which B gave up with `answer`.
    async fn last_release_of_b(&self, answer: &Value) -> SupervisorLeaseRelease {
        self.handed_on(answer).await;
        let released = self.other.released.lock();
        let mut of_work = released.iter().rev();
        of_work
            .find(|release| release.supervisor_id.as_deref() == Some("work"))
            .unwrap_or_else(|| panic!("B did not release work: {answer}, released {released:?}"))
            .clone()
    }
}

/// The user gives the bot up, or hosts another one, while B still imports its state: B hands on the
/// checkpoint it was given, whether it has an older copy of the bot or never ran it.
#[tokio::test]
async fn a_bot_given_up_during_its_import_is_handed_on_as_it_was_received() {
    for (copy_on_b, next) in [
        (true, json!({"action": "unhost"})),
        (true, json!({"action": "host", "supervisorId": "ops"})),
        (false, json!({"action": "unhost"})),
        (false, json!({"action": "host", "supervisorId": "ops"})),
    ] {
        for at in ["import", "staged"] {
            let case = format!("copy {copy_on_b}, {next}, {at}");
            let leased = Leased::start().await;
            let b = tempfile::tempdir().unwrap();
            let received = leased.hand_over_to(b.path(), copy_on_b).await;
            let stop = stop_takeover(at);
            leased.host_until(&stop).await;

            let left = leased.ask(next.clone()).await.unwrap();
            let release = leased.last_release_of_b(&left).await;
            assert_eq!(release.checkpoint_id, Some(received), "{case}");
            let (ran, reason) = leased.next_machine_runs(b.path()).await;
            assert_eq!(ran.as_deref(), Some("machine A"), "{case}: {reason}");
            assert_eq!(reason, Value::Null, "{case}");
        }
    }
}

/// The relay's grant arrives before the hub's start looks at the lease. The import still does not
/// hold the switch up: another bot is hosted while it runs, and the bot goes on as it was received.
#[tokio::test]
async fn an_import_granted_before_the_hub_opened_does_not_block_the_next_switch() {
    for at in ["import", "staged"] {
        let leased = Leased::start().await;
        let b = tempfile::tempdir().unwrap();
        let received = leased.hand_over_to(b.path(), true).await;
        GRANT_FIRST.set(true);
        let stop = stop_takeover(at);
        leased.host_until(&stop).await;
        // The import never goes on: only a switch that does not wait for it is answered.
        let hosted = leased.host("ops").await.unwrap();
        assert_eq!(hosted["holder"]["machineId"], "second-machine", "{hosted}");
        assert_eq!(
            leased.last_release_of_b(&hosted).await.checkpoint_id,
            Some(received),
            "{at}"
        );
        let (ran, reason) = leased.next_machine_runs(b.path()).await;
        assert_eq!(ran.as_deref(), Some("machine A"), "{at}: {reason}");
    }
}

/// The staged state cannot be opened: B says so and runs nothing. Doing what the message advises
/// neither hands B's older copy on nor leaves B stuck on the unusable file.
#[tokio::test]
async fn a_failed_import_never_turns_the_older_copy_into_the_newest_state() {
    let leased = Leased::start().await;
    let b = tempfile::tempdir().unwrap();
    let received = leased.hand_over_to(b.path(), true).await;
    let stop = stop_takeover("staged");
    leased.host_until(&stop).await;
    let staged = staged_database(&work_database(b.path())).unwrap();
    std::fs::write(&staged, "no database").unwrap();
    stop.go_on.notify_one();
    let mut followed = lease_followed().subscribe();
    let _ = tokio::time::timeout(LIMIT, followed.wait_for(|followed| followed.is_some()))
        .await
        .expect("the takeover ends")
        .unwrap();
    let failed = leased.listed("work").await["warning"].clone();
    assert_eq!(failed["code"], "SUPERVISOR_HUB_NOT_STARTED", "{failed}");
    let (_, running) = supervisor_view().unwrap();
    assert!(running.lock().await.is_none(), "no hub on the older copy");

    let left = leased.ask(json!({"action": "unhost"})).await.unwrap();
    let release = leased.last_release_of_b(&left).await;
    assert_eq!(release.checkpoint_id, Some(received));
    let again = leased.host("work").await.unwrap();
    assert_eq!(again["reason"], Value::Null, "{again}");
    assert_eq!(ran_on(b.path()).as_deref(), Some("machine A"));
    let (ran, reason) = leased.next_machine_runs(b.path()).await;
    assert_eq!(ran.as_deref(), Some("machine A"), "{reason}");
}

/// B is killed between the grant and the end of the takeover. After its restart it renews the same
/// lease, and still imports first. A had stopped its hub, which is not a stop of B's.
#[cfg(unix)]
#[tokio::test]
async fn a_takeover_cut_short_by_a_kill_is_finished_after_the_restart() {
    for at in ["import", "staged", "swapped"] {
        let leased = Leased::start().await;
        let b = tempfile::tempdir().unwrap();
        leased.hand_over_to(b.path(), true).await;
        // A again: it writes more and stops its hub.
        let from_b = Disks(vec![("second-machine", b.path().to_owned())]);
        leased
            .become_machine(&leased.relay, &leased.a_home(), Arc::new(from_b))
            .await;
        leased.host("work").await.unwrap();
        stop_hub().await;
        leased
            .become_machine(&leased.other, b.path(), leased.a_disk())
            .await;
        let stop = stop_takeover(at);
        leased.host_until(&stop).await;
        within("the daemon dies", die_for_test()).await;

        leased.start_again(b.path()).await;
        assert_eq!(ran_on(b.path()).as_deref(), Some("machine A"), "{at}");
        mark_as(&work_database(b.path()), "machine B, later");
        // A second restart does not import again over what B wrote since.
        within("the daemon dies", die_for_test()).await;
        leased.start_again(b.path()).await;
        assert_eq!(
            ran_on(b.path()).as_deref(),
            Some("machine B, later"),
            "{at}"
        );
        let (ran, reason) = leased.next_machine_runs(b.path()).await;
        assert_eq!(ran.as_deref(), Some("machine B, later"), "{at}: {reason}");
    }
}

/// A holder went away and its report cannot be continued, so B goes on with what it has. That is a
/// finished takeover: B's state becomes the bot's newest, and the warning outlives a restart.
#[tokio::test]
async fn a_takeover_with_the_own_copy_on_purpose_hands_that_copy_on() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    let mut a = leased.first_machine();
    leased.hold_on_a(&mut a).await;
    let b = leased.become_b(a).await;
    for machine in [&leased.relay, &leased.other] {
        machine
            .ahead
            .store(TTL_SECS + GRACE_SECS + 5, Ordering::SeqCst);
    }
    let refusal = ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED;
    let hosted = leased.host("work").await.unwrap();
    assert_eq!(hosted["reason"]["code"], refusal, "{hosted}");
    mark_as(&work_database(b.path()), "machine B");

    within("the daemon dies", die_for_test()).await;
    leased.start_again(b.path()).await;
    assert_eq!(leased.listed("work").await["warning"]["code"], refusal);
    let (ran, reason) = leased.next_machine_runs(b.path()).await;
    assert_eq!(ran.as_deref(), Some("machine B"), "{reason}");
}

/// The relay did not answer A's final release, and A takes the bot back: it runs on from its own
/// database, and the next machine gets what A wrote since.
#[tokio::test]
async fn a_bot_taken_back_after_an_unanswered_release_is_handed_on_with_its_newest_state() {
    let leased = Leased::start().await;
    leased.unhost_unheard(Missed::Unanswered).await;
    *leased.relay.release_fault.lock() = None;
    leased.host("work").await.unwrap();
    assert_eq!(final_release::kept(&bot("work")).await, Ok(None));
    mark_as(&work_database(&leased.a_home()), "machine A, later");
    let b = tempfile::tempdir().unwrap();
    leased
        .become_machine(&leased.other, b.path(), leased.a_disk())
        .await;

    let hosted = leased.host("work").await.unwrap();
    assert_eq!(hosted["reason"], Value::Null, "{hosted}");
    assert_eq!(ran_on(b.path()).as_deref(), Some("machine A, later"));
}

/// A release an earlier stop kept would end the hold this machine renews: the renewal drops it.
#[tokio::test]
async fn a_renewed_lease_drops_the_release_an_earlier_stop_kept() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    let handle = lease_handle().unwrap();
    final_release::keep(final_release::FinalRelease {
        supervisor_id: bot("work"),
        fence: handle.current_fence(),
        checkpoint_id: "c".repeat(64),
    })
    .await
    .unwrap();
    let forgotten = final_release::FORGOTTEN.with(Arc::clone);
    // A new relay session renews at once.
    leased.relay.connect(false);
    leased.relay.connect(true);
    // An earlier drop may have left its signal behind, so the file decides.
    let dropped = async {
        while final_release::kept(&bot("work")).await != Ok(None) {
            forgotten.notified().await;
        }
    };
    tokio::time::timeout(LIMIT, dropped)
        .await
        .expect("the renewal drops it");

    leased.relay_is_back().await;
    let work = leased.listed("work").await;
    assert_eq!(work["holder"]["machineId"], "owned-machine");
    let b = tempfile::tempdir().unwrap();
    leased
        .become_machine(&leased.other, b.path(), leased.a_disk())
        .await;
    leased.host("work").await.unwrap();
    assert_eq!(ran_on(b.path()).as_deref(), Some("machine A"));
}

/// Two bots wait for the relay beside a file that was damaged: both are sent, and the damaged one is
/// named to the person who asks.
#[tokio::test]
async fn a_damaged_kept_release_does_not_hold_the_others_back() {
    let leased = Leased::start().await;
    leased.create("ops").await;
    leased.host("ops").await.unwrap();
    let ops_fence = lease_handle().unwrap().current_fence();
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    let ops_checkpoint = leased.relay.released.lock()[0].checkpoint_id.clone();
    leased.unhost_unheard(Missed::Offline).await;
    final_release::keep(final_release::FinalRelease {
        supervisor_id: bot("ops"),
        fence: ops_fence,
        checkpoint_id: ops_checkpoint.unwrap(),
    })
    .await
    .unwrap();
    // Read first: the files are sent in the directory's order.
    let damaged = leased
        .a_home()
        .join("data/supervisor-final-release-aaa.json");
    std::fs::write(&damaged, "{").unwrap();

    leased.relay_is_back().await;
    assert_eq!(final_release::kept(&bot("work")).await, Ok(None));
    assert_eq!(final_release::kept(&bot("ops")).await, Ok(None));
    let left = crate::hub_runtime::lifecycle::LeftBot {
        hosted: HostedBot::Bot(bot("aaa")),
        lost: None,
    };
    let handover = crate::hub_runtime::bots::handover_of(Some(&left)).await;
    assert_eq!(handover["code"], "HANDOVER_FAILED", "{handover}");
    let b = tempfile::tempdir().unwrap();
    leased
        .become_machine(&leased.other, b.path(), leased.a_disk())
        .await;
    leased.host("work").await.unwrap();
    assert_eq!(ran_on(b.path()).as_deref(), Some("machine A"));
}

/// The final state cannot be written: the unhost says so instead of `null`, and what it advises
/// hands the bot over.
#[tokio::test]
async fn an_unhost_that_could_not_write_the_final_state_says_so() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    let dir = leased
        .a_home()
        .join("data")
        .join(cp::checkpoint_dir_name(&bot("work")));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::write(&dir, "in the way").unwrap();
    let left = leased.ask(json!({"action": "unhost"})).await.unwrap();
    assert_eq!(left["handover"]["code"], "HANDOVER_FAILED", "{left}");

    std::fs::remove_file(&dir).unwrap();
    leased.host("work").await.unwrap();
    let left = leased.ask(json!({"action": "unhost"})).await.unwrap();
    assert_eq!(left["handover"], Value::Null, "{left}");
    let b = tempfile::tempdir().unwrap();
    leased
        .become_machine(&leased.other, b.path(), leased.a_disk())
        .await;
    leased.host("work").await.unwrap();
    assert_eq!(ran_on(b.path()).as_deref(), Some("machine A"));
}

/// The release cannot be kept for a second try: the unhost says so.
#[tokio::test]
async fn an_unhost_that_could_not_keep_its_release_says_so() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    // A directory in the place of the file fails its write.
    let kept = leased
        .a_home()
        .join("data/supervisor-final-release-work.json");
    std::fs::create_dir_all(kept.join("in the way")).unwrap();
    let left = leased.ask(json!({"action": "unhost"})).await.unwrap();
    assert_eq!(left["handover"]["code"], "HANDOVER_FAILED", "{left}");
    // The one release it sent arrived.
    let b = tempfile::tempdir().unwrap();
    leased
        .become_machine(&leased.other, b.path(), leased.a_disk())
        .await;
    leased.host("work").await.unwrap();
    assert_eq!(ran_on(b.path()).as_deref(), Some("machine A"));
}

/// The record beside A's hub of the last takeover of `work`.
fn record_of_work(leased: &Leased) -> std::path::PathBuf {
    let path = crate::supervisor_takeover::path_for(&bot("work")).expect("a data directory");
    assert!(path.starts_with(leased.a_home()), "{path:?}");
    path
}

/// A cannot tell whether its copy is the newest one, so it names no state when it gives the bot
/// up, and the answer says so.
#[cfg(unix)]
#[tokio::test]
async fn giving_up_a_bot_with_a_damaged_takeover_record_says_nothing_was_handed_over() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    std::fs::write(record_of_work(&leased), "{").unwrap();
    die_for_test().await;
    leased.start_again(&leased.a_home()).await;

    let left = leased.ask(json!({"action": "unhost"})).await.unwrap();

    assert_eq!(left["handover"]["code"], "HANDOVER_FAILED", "{left}");
    let released = leased.relay.released.lock();
    assert_eq!(released.last().unwrap().checkpoint_id, None);
}

/// Once the takeover is known to be finished, a record that can no longer be written or read back
/// does not keep the state from being handed on.
#[tokio::test]
async fn a_takeover_record_that_cannot_be_written_later_does_not_stop_the_handover() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    let record = record_of_work(&leased);
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();

    let left = leased.ask(json!({"action": "unhost"})).await.unwrap();

    assert_eq!(left["handover"], Value::Null, "{left}");
    let released = leased.relay.released.lock();
    assert!(released.last().unwrap().checkpoint_id.is_some());
}

/// A machine upgraded while it held the bot has no record, and hands its state on.
#[tokio::test]
async fn giving_up_a_bot_without_a_takeover_record_hands_its_state_on() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    std::fs::remove_file(record_of_work(&leased)).unwrap();
    die_for_test().await;
    leased.start_again(&leased.a_home()).await;

    let left = leased.ask(json!({"action": "unhost"})).await.unwrap();

    assert_eq!(left["handover"], Value::Null, "{left}");
    let released = leased.relay.released.lock();
    assert!(released.last().unwrap().checkpoint_id.is_some());
}
