//! Gaps left by a daemon that does not keep pane continuity. Process liveness is injected.
use super::store::{put_layout, put_record};
use ferryx_daemon::daemon::crash_supervisor::RestartLog;
use ferryx_daemon::daemon::owner_admission::{publish_owner, AdmissionPaths};
use ferryx_daemon::daemon::pane_continuity::generation::{
    older_start_logged, open_generation, read_previous_owner, read_remote_sessions,
    release_exited_predecessors, DaemonStart, Generation, GenerationGap, GenerationStart,
    PreviousOwner, RemoteSessionsFile, OLDER_VERSION_RAN,
};
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneContinuity, PaneContinuityStore, PaneRecord, PaneState,
};
use ferryx_daemon::daemon::protocol::PaneContinuityState;
use std::{collections::HashSet, path::PathBuf, time::Duration};

const PREDECESSOR: u32 = 100;
/// Later than any store write, so a hand-written line is always newer than the records.
const LATER: &str = "ts=99999999999999";

fn alive(pid: u32) -> Option<u64> {
    (pid == PREDECESSOR).then_some(7)
}

fn exited(_pid: u32) -> Option<u64> {
    None
}

struct Fixture {
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            directory: tempfile::tempdir().expect("store directory"),
        }
    }

    fn store(&self) -> PaneContinuityStore {
        PaneContinuityStore::load(self.directory.path())
    }

    fn remote(&self) -> PathBuf {
        self.directory.path().join("remote_sessions.json")
    }

    fn log(&self) -> PathBuf {
        self.directory.path().join("daemon-crash.log")
    }

    fn write_remote(&self, content: &str) {
        std::fs::write(self.remote(), content).expect("write remote sessions");
    }

    fn write_log(&self, content: &str) {
        std::fs::write(self.log(), content).expect("write crash log");
    }

    fn open(&self, epoch: u64, start: DaemonStart, held: &[&str], pids: &[u32]) -> Generation {
        let start = GenerationStart {
            epoch,
            start,
            crash_log: Some(self.log()),
            remote_sessions: self.remote(),
            previous_owner: None,
            held: held.iter().map(|id| id.to_string()).collect(),
            predecessor_pids: pids.to_vec(),
        };
        open_generation(&self.store(), &start, &alive).expect("generation opened")
    }

    fn cold(&self, epoch: u64) -> Generation {
        self.open(epoch, DaemonStart::Cold, &[], &[])
    }

    /// A cold start that found `previous_owner` and no other evidence.
    fn open_after(&self, epoch: u64, previous_owner: Option<PreviousOwner>) -> Generation {
        let start = GenerationStart {
            epoch,
            start: DaemonStart::Cold,
            crash_log: Some(self.log()),
            remote_sessions: self.remote(),
            previous_owner,
            held: HashSet::new(),
            predecessor_pids: Vec::new(),
        };
        open_generation(&self.store(), &start, &alive).expect("generation opened")
    }

    fn record(&self, session_id: &str) -> PaneRecord {
        self.store().records().records[session_id].clone()
    }
}

fn handover(predecessor_epoch: u64) -> DaemonStart {
    DaemonStart::Handover { predecessor_epoch }
}

/// A daemon at epoch 1 that wrote its remote sessions and then recorded one running pane.
fn after_new_daemon() -> Fixture {
    let fixture = Fixture::new();
    fixture.write_remote("new");
    fixture.cold(1);
    put_record(&fixture.store(), "a").expect("record");
    fixture
}

fn assert_interrupted_by_gap(fixture: &Fixture, session_id: &str) {
    let record = fixture.record(session_id);
    assert_eq!(record.state, PaneState::Running);
    assert_eq!(
        record.continuity,
        PaneContinuity {
            state: PaneContinuityState::Interrupted,
            reason: Some(OLDER_VERSION_RAN.into()),
        }
    );
}

#[test]
fn continuity_generation_gap_new_then_new_keeps_the_records() {
    let fixture = after_new_daemon();
    fixture.write_log(&format!("{LATER} event=start pid=1 continuity=1\n"));
    let before = fixture.record("a");

    let generation = fixture.cold(2);

    assert_eq!(generation.gap, GenerationGap::None);
    assert_eq!(generation.previous.daemon_epoch, 1);
    assert_eq!(fixture.record("a"), before);
    assert_eq!(fixture.store().records().header.daemon_epoch, 2);
}

/// An older daemon killed without a graceful stop leaves only its owner record: no crash log
/// line (systemd and task start it directly) and, without a paired pane, no remote write.
#[test]
fn continuity_generation_gap_an_older_owner_record_interrupts() {
    let fixture = after_new_daemon();
    let owner = fixture.directory.path().join("owner.json");
    std::fs::write(
        &owner,
        r#"{"pid":1,"startTime":1,"generationKey":"older","epoch":7}"#,
    )
    .expect("write owner record");
    std::fs::File::options()
        .write(true)
        .open(&owner)
        .expect("open owner record")
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
        .expect("date the owner record");
    let previous_owner = read_previous_owner(&owner);
    assert_eq!(previous_owner.map(|owner| owner.epoch), Some(7));

    let generation = fixture.open_after(2, previous_owner);

    assert_eq!(generation.gap, GenerationGap::OlderVersionRan);
    assert_interrupted_by_gap(&fixture, "a");
}

#[test]
fn continuity_generation_gap_a_daemon_killed_before_its_stamp_still_restores() {
    let fixture = after_new_daemon();
    let before = fixture.record("a");
    let paths = AdmissionPaths::for_endpoint(&fixture.directory.path().join("daemon.sock"));
    publish_owner(&paths, "newer", 7, None).expect("publish owner record");
    std::fs::File::options()
        .write(true)
        .open(&paths.owner)
        .expect("open owner record")
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
        .expect("date the owner record");

    let generation = fixture.open_after(2, read_previous_owner(&paths.owner));

    assert_eq!(generation.gap, GenerationGap::None);
    assert_eq!(fixture.record("a"), before);
}

#[test]
fn continuity_generation_gap_a_daemon_dying_before_its_first_write_keeps_the_older_owner() {
    let fixture = after_new_daemon();
    let paths = AdmissionPaths::for_endpoint(&fixture.directory.path().join("daemon.sock"));
    std::fs::write(
        &paths.owner,
        r#"{"pid":1,"startTime":1,"generationKey":"older","epoch":7}"#,
    )
    .expect("write owner record");
    std::fs::File::options()
        .write(true)
        .open(&paths.owner)
        .expect("open owner record")
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
        .expect("date the owner record");
    let older = read_previous_owner(&paths.owner);

    // The next daemon publishes itself over that record and dies before stamping.
    publish_owner(&paths, "newer", 2, older).expect("publish owner record");

    assert_eq!(read_previous_owner(&paths.owner), older);
    let generation = fixture.open_after(3, read_previous_owner(&paths.owner));
    assert_eq!(generation.gap, GenerationGap::OlderVersionRan);
    assert_interrupted_by_gap(&fixture, "a");
}

#[test]
fn continuity_generation_gap_an_ordinary_restart_still_restores() {
    let later = 99_999_999_999_999;
    for previous_owner in [
        // A crash: the record is the dead daemon's own.
        Some(PreviousOwner {
            epoch: 1,
            modified_ms: later,
        }),
        // Left over from before the records were written.
        Some(PreviousOwner {
            epoch: 7,
            modified_ms: 0,
        }),
        // A reboot cleared the runtime directory.
        None,
    ] {
        let fixture = after_new_daemon();
        let before = fixture.record("a");

        let generation = fixture.open_after(2, previous_owner);

        assert_eq!(generation.gap, GenerationGap::None, "{previous_owner:?}");
        assert_eq!(fixture.record("a"), before, "{previous_owner:?}");
    }
}

#[test]
fn continuity_generation_gap_every_start_stamps_its_epoch_without_panes() {
    let fixture = Fixture::new();

    assert_eq!(fixture.cold(5).gap, GenerationGap::None);

    assert_eq!(fixture.store().records().header.daemon_epoch, 5);
}

#[test]
fn continuity_generation_gap_older_start_line_interrupts_lost_panes() {
    for event in ["start", "restart"] {
        let fixture = after_new_daemon();
        fixture.write_log(&format!("{LATER} event={event} pid=1 decision=supervise\n"));

        assert_eq!(fixture.cold(2).gap, GenerationGap::OlderVersionRan);

        assert_interrupted_by_gap(&fixture, "a");
    }
}

#[test]
fn continuity_generation_gap_rewritten_remote_sessions_interrupts_lost_panes() {
    let fixture = after_new_daemon();
    fixture.write_remote("written by the older daemon");

    assert_eq!(fixture.cold(2).gap, GenerationGap::OlderVersionRan);

    assert_interrupted_by_gap(&fixture, "a");
}

#[test]
fn continuity_generation_gap_missing_expected_remote_sessions_is_a_gap() {
    let fixture = after_new_daemon();
    std::fs::remove_file(fixture.remote()).expect("remove remote sessions");

    assert_eq!(fixture.cold(2).gap, GenerationGap::OlderVersionRan);
}

#[test]
fn continuity_generation_gap_missing_log_leaves_the_file_to_decide() {
    let fixture = after_new_daemon();
    assert!(!fixture.log().exists());

    assert_eq!(fixture.cold(2).gap, GenerationGap::None);
}

#[test]
fn continuity_generation_gap_malformed_log_lines_are_ignored() {
    let fixture = after_new_daemon();
    fixture.write_log(&format!(
        "\nevent=start\nts=soon event=start pid=1\nts= event=restart\n\
         {LATER}\n{LATER} event=banner text=event=start\n\u{fffd}\u{0} event=start\n"
    ));

    assert_eq!(fixture.cold(2).gap, GenerationGap::None);
}

#[test]
fn continuity_generation_gap_older_line_before_the_store_is_stale() {
    assert!(!older_start_logged("ts=10 event=start pid=1\n", 10));
    assert!(older_start_logged("ts=11 event=start pid=1\n", 10));
}

#[test]
fn continuity_generation_gap_crash_log_writer_marks_start_and_restart() {
    let fixture = Fixture::new();
    let log = RestartLog::at(fixture.log());
    log.record_start(1).expect("start line");
    log.record_unattended_start(2).expect("unattended line");
    log.record_restart(3, 1, Duration::from_millis(1))
        .expect("restart line");

    let text = std::fs::read_to_string(fixture.log()).expect("read crash log");

    assert_eq!(text.lines().count(), 3);
    assert!(!older_start_logged(&text, 0), "{text}");
}

#[test]
fn continuity_generation_gap_handover_from_the_stamped_epoch_keeps_everything() {
    let fixture = after_new_daemon();
    put_layout(&fixture.store(), 3).expect("layout");

    let generation = fixture.open(2, handover(1), &[], &[]);

    assert_eq!(generation.gap, GenerationGap::None);
    assert_eq!(fixture.store().layouts().layouts.len(), 1);
    assert_eq!(fixture.record("a").state, PaneState::Running);
}

#[test]
fn continuity_generation_gap_older_predecessor_writing_last_still_restores_panes() {
    let fixture = after_new_daemon();
    let handed_over = fixture.open(2, handover(99), &["a"], &[PREDECESSOR]);
    assert_eq!(handed_over.gap, GenerationGap::OlderVersionHandedOver);
    fixture.write_remote("written by the draining predecessor");

    // The successor is killed before it sees the predecessor exit.
    let generation = fixture.cold(3);

    assert_eq!(generation.gap, GenerationGap::None);
    let record = fixture.record("a");
    assert_eq!(record.state, PaneState::Running);
    assert_eq!(record.continuity.state, PaneContinuityState::Interrupted);
    assert_eq!(record.continuity.reason.as_deref(), Some("test"));
}

#[test]
fn continuity_generation_gap_rollback_hidden_by_handover_never_restores_stale_panes() {
    let fixture = after_new_daemon();
    put_record(&fixture.store(), "adopted").expect("record");
    put_layout(&fixture.store(), 3).expect("layout");

    // The older daemon closed "a" and left no trace of it; only "adopted" came across.
    let generation = fixture.open(3, handover(2), &["adopted"], &[]);

    assert_eq!(generation.gap, GenerationGap::OlderVersionHandedOver);
    assert!(fixture.store().layouts().layouts.is_empty());
    let dropped = fixture.record("a");
    assert_eq!(dropped.state, PaneState::NotRunning);
    assert_eq!(dropped.continuity, PaneContinuity::default());
    assert_eq!(dropped.reason.as_deref(), Some(OLDER_VERSION_RAN));
    assert_eq!(fixture.record("adopted").state, PaneState::Running);

    // Killed afterwards: the decision is already on disk.
    assert_eq!(fixture.cold(4).gap, GenerationGap::None);
    assert_eq!(fixture.record("a").state, PaneState::NotRunning);
}

#[test]
fn continuity_generation_gap_handover_keeps_closed_records_closed() {
    let fixture = after_new_daemon();
    fixture
        .store()
        .update_records_blocking(|file| {
            file.records.get_mut("a").expect("record").state = PaneState::Closed;
            Ok::<_, std::convert::Infallible>(())
        })
        .expect("written")
        .expect("accepted");

    fixture.open(3, handover(0), &[], &[]);

    assert_eq!(fixture.record("a").state, PaneState::Closed);
}

#[test]
fn continuity_generation_gap_draining_predecessor_is_cleared_and_stamped_on_exit() {
    let fixture = after_new_daemon();
    fixture.open(2, handover(1), &["a"], &[PREDECESSOR, 101]);
    let listed = fixture
        .store()
        .records()
        .header
        .draining_predecessors
        .clone();
    assert_eq!(listed.len(), 1, "an exited predecessor is not listed");
    fixture.write_remote("the predecessor's last write");

    let store = fixture.store();
    let running = release_exited_predecessors(&store, &fixture.remote(), &alive);
    assert_eq!(running.expect("still draining"), 1);
    let released = release_exited_predecessors(&store, &fixture.remote(), &exited);
    assert_eq!(released.expect("released"), 0);

    let header = fixture.store().records().header.clone();
    assert!(header.draining_predecessors.is_empty());
    let RemoteSessionsFile::Present(file) = read_remote_sessions(&fixture.remote()) else {
        panic!("remote sessions must be readable");
    };
    assert_eq!(header.remote_sessions_digest, Some(file.digest));
    assert_eq!(fixture.cold(3).gap, GenerationGap::None);
    fixture.write_remote("an older daemon ran afterwards");
    assert_eq!(fixture.cold(4).gap, GenerationGap::OlderVersionRan);
}

// DaemonServer starts background tasks, so it needs a Tokio runtime.
#[tokio::test]
async fn continuity_generation_gap_own_remote_write_is_stamped() {
    let server = ferryx_daemon::daemon::server::DaemonServer::new_with_paths(None, None);
    let service = server.session_service();
    let remote = service.remote_sessions_path.clone();
    let opened = GenerationStart {
        epoch: server.epoch(),
        start: DaemonStart::Cold,
        crash_log: None,
        remote_sessions: remote.clone(),
        previous_owner: None,
        held: HashSet::new(),
        predecessor_pids: Vec::new(),
    };
    open_generation(&service.pane_continuity, &opened, &exited).expect("generation opened");
    assert_eq!(
        service
            .pane_continuity
            .records()
            .header
            .remote_sessions_digest,
        None
    );

    service
        .persist_remote_sessions_at(remote.clone())
        .await
        .expect("persisted");

    let RemoteSessionsFile::Present(file) = read_remote_sessions(&remote) else {
        panic!("remote sessions must be readable");
    };
    let header = service.pane_continuity.records().header.clone();
    assert_eq!(header.remote_sessions_digest, Some(file.digest));
    assert_eq!(header.remote_sessions_mtime_ms, Some(file.mtime_ms));
}
