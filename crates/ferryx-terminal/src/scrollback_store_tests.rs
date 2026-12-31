use super::*;
use crate::output_hub::TerminalOutputHub;

/// Small enough that a snapshot leaves room in a test segment.
const RING: usize = 4096;
const SMALL: ScrollbackLimits = ScrollbackLimits {
    session_bytes: 64 * 1024,
    total_bytes: 1024 * 1024,
    segment_bytes: 16 * 1024,
    queue_bytes: 4 * 1024 * 1024,
    end_grace: Duration::from_secs(60),
};

/// The parts of a daemon that hold scrollback. Dropping it is the crash: nothing is flushed that
/// [`Daemon::settle`] did not already see on disk.
struct Daemon {
    hub: TerminalOutputHub,
    store: Arc<ScrollbackStore>,
}

impl Daemon {
    fn start(dir: &Path, limits: ScrollbackLimits, ring: usize) -> Self {
        let daemon = Self {
            hub: TerminalOutputHub::new(ring),
            store: ScrollbackStore::open(dir, limits).unwrap(),
        };
        daemon.hub.install_scrollback(Arc::clone(&daemon.store));
        daemon
    }

    fn open_pane(&self, id: &str, lost: &[&str]) {
        let lost: Vec<String> = lost.iter().map(|id| id.to_string()).collect();
        drop(self.hub.register_session(id));
        self.hub.record_initial_size(id, 80, 24);
        let restored = self.hub.restore_scrollback(id, &lost);
        self.hub.persist_scrollback(id, restored);
    }

    fn print(&self, id: &str, text: &str) {
        self.hub
            .publish(id, text.as_bytes().to_vec())
            .expect("published");
    }

    fn print_lines(&self, id: &str, range: std::ops::Range<u32>) {
        for index in range {
            self.print(id, &line(index));
        }
    }

    fn settle(&self) {
        self.store.settle();
    }

    fn stored(&self, id: &str) -> StoredHistory {
        self.store.load(id, usize::MAX).expect("a stored log")
    }
}

fn line(index: u32) -> String {
    format!("{index:098}\r\n")
}

fn lines(range: std::ops::Range<u32>) -> String {
    range.map(line).collect()
}

fn text(history: &StoredHistory) -> String {
    history
        .records
        .iter()
        .filter_map(|record| match record {
            HistoryRecord::Output(bytes) => Some(String::from_utf8_lossy(bytes)),
            _ => None,
        })
        .collect()
}

fn segments(dir: &Path, id: &str) -> Vec<PathBuf> {
    let dir = dir.join(id);
    segment_indexes(&dir)
        .unwrap()
        .into_iter()
        .map(|index| segment_path(&dir, index))
        .collect()
}

fn stored_bytes(dir: &Path, id: &str) -> u64 {
    segments(dir, id)
        .iter()
        .map(|path| std::fs::metadata(path).unwrap().len())
        .sum()
}

#[test]
fn a_crash_restores_the_scrollback_and_so_does_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let limits = ScrollbackLimits::default();
    let first = Daemon::start(dir.path(), limits, 64 * 1024);
    first.open_pane("first", &[]);
    first.print("first", "from the first daemon\r\n");
    first.settle();
    drop(first);

    let second = Daemon::start(dir.path(), limits, 64 * 1024);
    second.open_pane("second", &["first"]);
    second.print("second", "from the second daemon\r\n");
    second.hub.discard_scrollback("first");
    second.settle();
    assert!(!dir.path().join("first").exists());
    let shown = second.hub.subscribe_with_sequence("second", None).unwrap();
    assert!(!shown.snapshot.history_incomplete);
    let shown = String::from_utf8_lossy(&shown.snapshot.history).into_owned();
    assert_eq!(shown.matches("from the first daemon").count(), 1);
    drop(second);

    let third = Daemon::start(dir.path(), limits, 64 * 1024);
    third.open_pane("third", &["second"]);
    let shown = third.hub.subscribe_with_sequence("third", None).unwrap();
    assert!(!shown.snapshot.history_incomplete);
    let shown = String::from_utf8_lossy(&shown.snapshot.history).into_owned();
    let at = |text: &str| {
        assert_eq!(shown.matches(text).count(), 1, "{text}: {shown:?}");
        shown.find(text).unwrap()
    };
    assert!(at("from the first daemon") < at("from the second daemon"));
}

#[test]
fn a_torn_log_restores_its_whole_part_and_reports_the_rest_missing() {
    let dir = tempfile::tempdir().unwrap();
    let old = Daemon::start(dir.path(), ScrollbackLimits::default(), 64 * 1024);
    old.open_pane("old", &[]);
    old.print("old", "kept\r\n");
    old.print("old", "torn away\r\n");
    old.settle();
    drop(old);
    let log = std::fs::OpenOptions::new()
        .write(true)
        .open(segments(dir.path(), "old").last().unwrap())
        .unwrap();
    log.set_len(log.metadata().unwrap().len() - 3).unwrap();
    drop(log);

    let new = Daemon::start(dir.path(), ScrollbackLimits::default(), 64 * 1024);
    new.open_pane("new", &["old"]);
    let shown = new.hub.subscribe_with_sequence("new", None).unwrap();
    assert!(shown.snapshot.history_incomplete);
    let history = String::from_utf8_lossy(&shown.snapshot.history).into_owned();
    assert!(history.contains("kept"), "{history:?}");
    assert!(!history.contains("torn away"), "{history:?}");
    assert!(history.contains("output stream gap"), "{history:?}");
    let resumed = new.hub.subscribe_with_sequence("new", Some(1)).unwrap();
    assert!(resumed.snapshot.gap.is_some());
}

#[test]
fn a_restored_pane_is_free_of_the_lost_programs_modes() {
    let dir = tempfile::tempdir().unwrap();
    let old = Daemon::start(dir.path(), ScrollbackLimits::default(), 64 * 1024);
    old.open_pane("old", &[]);
    old.print(
        "old",
        "shell\r\n\x1b[?1049h\x1b[?2004h\x1b[?1000hfull screen",
    );
    old.settle();
    drop(old);

    let new = Daemon::start(dir.path(), ScrollbackLimits::default(), 64 * 1024);
    new.open_pane("new", &["old"]);
    assert!(!new.hub.is_bracketed_paste_enabled("new"));
    let shown = new.hub.subscribe_with_sequence("new", None).unwrap();
    let mut screen = crate::screen_mirror::ScreenMirror::new(80, 24).unwrap();
    screen.feed_replay(&shown.snapshot.history);
    assert!(!screen.is_alternate_screen());
}

#[test]
fn segments_join_without_repeating_or_losing_output() {
    let dir = tempfile::tempdir().unwrap();
    let limits = ScrollbackLimits {
        session_bytes: 1024 * 1024,
        ..SMALL
    };
    let daemon = Daemon::start(dir.path(), limits, RING);
    daemon.open_pane("pane", &[]);
    daemon.print_lines("pane", 0..300);
    daemon.hub.begin_resize("pane", 100, 30).unwrap().commit();
    daemon.print_lines("pane", 300..600);
    daemon.settle();
    assert!(segments(dir.path(), "pane").len() > 2);

    let stored = daemon.stored("pane");
    assert!(!stored.partial);
    assert_eq!(text(&stored), lines(0..600));
    let resized = stored
        .records
        .iter()
        .position(|record| *record == HistoryRecord::Resize(100, 30))
        .expect("the resize");
    assert_eq!(
        stored.records[resized + 1],
        HistoryRecord::Output(line(300).into())
    );
}

#[test]
fn a_session_over_its_limit_loses_its_oldest_output_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::start(dir.path(), SMALL, RING);
    daemon.open_pane("pane", &[]);
    daemon.print_lines("pane", 0..2000);
    daemon.settle();
    assert!(stored_bytes(dir.path(), "pane") <= SMALL.session_bytes);

    let stored = daemon.stored("pane");
    assert!(stored.partial);
    assert_eq!(stored.records.first(), Some(&HistoryRecord::Gap));
    assert!(text(&stored).ends_with(&lines(1900..2000)));
    // What a session can hold is all there, so nothing a pane would show is missing.
    assert!(!daemon.store.load("pane", 8 * 1024).unwrap().partial);
}

#[test]
fn the_total_limit_takes_abandoned_logs_before_running_ones() {
    let dir = tempfile::tempdir().unwrap();
    let old = Daemon::start(dir.path(), SMALL, RING);
    for id in ["older", "newer"] {
        old.open_pane(id, &[]);
        old.print_lines(id, 0..100);
    }
    old.settle();
    drop(old);
    for (id, seconds) in [("older", 1_000), ("newer", 2_000)] {
        for path in segments(dir.path(), id) {
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        }
    }

    // Three logs of a hundred lines are about 35 KiB.
    let limits = ScrollbackLimits {
        total_bytes: 30 * 1024,
        ..SMALL
    };
    let new = Daemon::start(dir.path(), limits, RING);
    new.open_pane("running", &[]);
    new.print_lines("running", 0..100);
    new.settle();
    assert_eq!(new.stored("older").records, [HistoryRecord::Gap]);
    assert!(new.stored("older").partial);
    assert!(!new.stored("newer").partial);
    assert!(!new.stored("running").partial);

    new.print_lines("running", 100..600);
    new.settle();
    assert_eq!(new.stored("newer").records, [HistoryRecord::Gap]);
    let running = new.stored("running");
    assert!(running.partial);
    assert!(text(&running).ends_with(&line(599)));
    assert!(stored_bytes(dir.path(), "running") <= limits.total_bytes);

    new.open_pane("restored", &["older"]);
    let shown = new.hub.subscribe_with_sequence("restored", None).unwrap();
    assert!(shown.snapshot.history_incomplete);
}

#[test]
fn output_past_the_queue_limit_is_left_out_as_a_gap() {
    let dir = tempfile::tempdir().unwrap();
    let limits = ScrollbackLimits {
        queue_bytes: 4,
        ..SMALL
    };
    let daemon = Daemon::start(dir.path(), limits, RING);
    daemon.open_pane("pane", &[]);
    daemon.print("pane", "longer than the queue\r\n");
    daemon.print("pane", "ok");
    let stored = daemon.stored("pane");
    assert!(stored.partial);
    assert_eq!(stored.records.first(), Some(&HistoryRecord::Gap));
    assert_eq!(text(&stored), "ok");
}

#[test]
fn a_handover_continues_the_log_and_the_old_daemon_leaves_it_alone() {
    let dir = tempfile::tempdir().unwrap();
    let old = Daemon::start(dir.path(), SMALL, RING);
    old.open_pane("pane", &[]);
    old.print("pane", "before\r\n");
    old.store.suspend(true);
    old.print("pane", "between\r\n");

    // The successor adopts the session before it owns the data directory.
    let hub = TerminalOutputHub::new(RING);
    let state = old.hub.export_session_state("pane").unwrap();
    hub.import_session_state("pane", state).unwrap();
    hub.persist_scrollback("pane", None);
    let store = ScrollbackStore::open(dir.path(), SMALL).unwrap();
    hub.install_scrollback(Arc::clone(&store));
    let new = Daemon { hub, store };
    new.print("pane", "after\r\n");
    old.hub.remove_session("pane");
    old.settle();

    let stored = new.stored("pane");
    assert_eq!(text(&stored), "before\r\nbetween\r\nafter\r\n");
    assert!(!stored.partial);
}

#[test]
fn an_aborted_handover_goes_on_writing_without_a_gap() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::start(dir.path(), SMALL, RING);
    daemon.open_pane("pane", &[]);
    daemon.print("pane", "before\r\n");
    daemon.store.suspend(true);
    daemon.print("pane", "meanwhile\r\n");
    daemon.settle();
    assert!(daemon.stored("pane").partial, "nobody has continued it yet");
    daemon.store.resume();
    daemon.print("pane", "after\r\n");

    let stored = daemon.stored("pane");
    assert_eq!(text(&stored), "before\r\nmeanwhile\r\nafter\r\n");
    assert!(!stored.partial);
}

#[test]
fn a_closed_pane_leaves_nothing_and_an_ended_one_only_for_the_grace_period() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::start(dir.path(), SMALL, RING);
    for id in ["closed", "ended"] {
        daemon.open_pane(id, &[]);
        daemon.print(id, "output\r\n");
    }
    daemon.hub.remove_session("closed");
    daemon.hub.end_session("ended");
    assert!(daemon.store.load("closed", usize::MAX).is_none());
    assert_eq!(text(&daemon.stored("ended")), "output\r\n");
    drop(daemon);

    let limits = ScrollbackLimits {
        end_grace: Duration::ZERO,
        ..SMALL
    };
    let daemon = Daemon::start(dir.path(), limits, RING);
    daemon.open_pane("done", &[]);
    daemon.print("done", "output\r\n");
    daemon.hub.end_session("done");
    assert!(daemon.store.load("done", usize::MAX).is_none());
}

#[cfg(unix)]
#[test]
fn logs_are_readable_by_their_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::start(dir.path(), SMALL, RING);
    daemon.open_pane("pane", &[]);
    daemon.print("pane", "secret\r\n");
    daemon.settle();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir.path().join("pane")), 0o700);
    assert_eq!(mode(&segments(dir.path(), "pane")[0]), 0o600);
}
