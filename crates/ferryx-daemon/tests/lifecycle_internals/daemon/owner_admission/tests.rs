use super::*;
use std::collections::HashMap;

const NOW_MS: u64 = 1_000_000_000;

struct FakeProbe {
    lock: LockState,
    record: Result<Option<OwnerRecord>, String>,
    processes: HashMap<u32, u64>,
    endpoint: Result<Endpoint, String>,
    starting: Result<Option<StartingRecord>, String>,
    now_ms: u64,
}

impl FakeProbe {
    fn new(lock: LockState, endpoint: Endpoint) -> Self {
        Self {
            lock,
            record: Ok(None),
            processes: HashMap::new(),
            endpoint: Ok(endpoint),
            starting: Ok(None),
            now_ms: NOW_MS,
        }
    }

    fn with_record(mut self, pid: u32, start_time: u64) -> Self {
        self.record = Ok(Some(OwnerRecord {
            pid,
            start_time,
            generation_key: "gen-a".to_string(),
            epoch: 1,
            supervisor_pid: None,
            supervisor_start_time: None,
            audit_session_id: None,
            continuity: false,
        }));
        self
    }

    fn with_watchdog(mut self, pid: u32, start_time: u64) -> Self {
        if let Ok(Some(record)) = &mut self.record {
            record.supervisor_pid = Some(pid);
            record.supervisor_start_time = Some(start_time);
        }
        self
    }

    fn with_process(mut self, pid: u32, start_time: u64) -> Self {
        self.processes.insert(pid, start_time);
        self
    }

    fn with_starting_age_ms(mut self, age_ms: u64) -> Self {
        self.starting = Ok(Some(StartingRecord {
            launcher_pid: 4242,
            launcher_start_time: 7,
            generation_key: "gen-b".to_string(),
            started_at_unix_ms: self.now_ms - age_ms,
        }));
        self
    }
}

impl OwnerProbe for FakeProbe {
    fn lock_state(&self) -> LockState {
        self.lock
    }
    fn read_record(&self) -> Result<Option<OwnerRecord>, String> {
        self.record.clone()
    }
    fn process_start_time(&self, pid: u32) -> Option<u64> {
        self.processes.get(&pid).copied()
    }
    fn endpoint(&self) -> Result<Endpoint, String> {
        self.endpoint.clone()
    }
    fn read_starting(&self) -> Result<Option<StartingRecord>, String> {
        self.starting.clone()
    }
    fn now_unix_ms(&self) -> u64 {
        self.now_ms
    }
}

fn is_unknown(state: &OwnerState) -> bool {
    matches!(state, OwnerState::Unknown { .. })
}

#[test]
fn row1_lock_error_is_unknown_even_with_alive_record() {
    let probe = FakeProbe::new(LockState::Error, Endpoint::Answers)
        .with_record(10, 100)
        .with_process(10, 100);
    assert!(is_unknown(&classify_owner(&probe)));
}

#[test]
fn row1_probe_error_is_unknown() {
    let mut probe = FakeProbe::new(LockState::Free, Endpoint::Missing);
    probe.record = Err("corrupt owner.json".to_string());
    assert!(is_unknown(&classify_owner(&probe)));

    let mut probe = FakeProbe::new(LockState::Free, Endpoint::Missing);
    probe.endpoint = Err("permission denied".to_string());
    assert!(is_unknown(&classify_owner(&probe)));

    let mut probe = FakeProbe::new(LockState::Free, Endpoint::Missing);
    probe.starting = Err("corrupt starting.json".to_string());
    assert!(is_unknown(&classify_owner(&probe)));
}

#[test]
fn row2_held_with_matching_alive_record_is_alive() {
    let probe = FakeProbe::new(LockState::Held, Endpoint::Answers)
        .with_record(10, 100)
        .with_process(10, 100);
    assert_eq!(
        classify_owner(&probe),
        OwnerState::Alive {
            pid: 10,
            start_time: 100
        }
    );
}

#[test]
fn row3_held_with_reused_pid_is_unknown() {
    let probe = FakeProbe::new(LockState::Held, Endpoint::Answers)
        .with_record(10, 100)
        .with_process(10, 999);
    assert!(is_unknown(&classify_owner(&probe)));
}

#[test]
fn row4_free_lock_with_answering_endpoint_is_unknown() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Answers);
    assert!(is_unknown(&classify_owner(&probe)));
}

#[test]
fn row4_free_lock_with_silent_endpoint_is_absent() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Silent);
    assert_eq!(classify_owner(&probe), OwnerState::Absent);
}

/// A silent endpoint never outranks the lock: held stays Alive or Unknown, and a free lock
/// still honours rows 5 and 5b.
#[test]
fn silent_endpoint_is_missing_only_behind_a_free_lock() {
    let held_alive = FakeProbe::new(LockState::Held, Endpoint::Silent)
        .with_record(10, 100)
        .with_process(10, 100);
    assert_eq!(
        classify_owner(&held_alive),
        OwnerState::Alive {
            pid: 10,
            start_time: 100
        }
    );
    assert!(is_unknown(&classify_owner(&FakeProbe::new(
        LockState::Held,
        Endpoint::Silent
    ))));
    let free_alive_record = FakeProbe::new(LockState::Free, Endpoint::Silent)
        .with_record(10, 100)
        .with_process(10, 100);
    assert!(is_unknown(&classify_owner(&free_alive_record)));
    let pending = FakeProbe::new(LockState::Free, Endpoint::Silent).with_starting_age_ms(0);
    assert!(is_unknown(&classify_owner(&pending)));
}

/// A connect that does not complete in the window (the Windows loopback case) is Silent, not
/// a probe error: a probe error is row 1 Unknown and blocks every start for good.
#[test]
fn timed_out_connect_is_silent_and_refused_is_missing() {
    assert_eq!(
        unanswered_connect(ErrorKind::TimedOut),
        Some(Endpoint::Silent)
    );
    assert_eq!(
        unanswered_connect(ErrorKind::WouldBlock),
        Some(Endpoint::Silent)
    );
    assert_eq!(
        unanswered_connect(ErrorKind::ConnectionRefused),
        Some(Endpoint::Missing)
    );
    assert_eq!(
        unanswered_connect(ErrorKind::NotFound),
        Some(Endpoint::Missing)
    );
    assert_eq!(unanswered_connect(ErrorKind::PermissionDenied), None);
}

/// The run-int1 Q08b shape on a real socket: a bound listener that nobody accepts on. Behind
/// a free lock it is Absent (a start is allowed); behind a held lock it is never Absent.
#[cfg(unix)]
#[test]
fn stale_listener_that_never_answers_admits_only_while_the_lock_is_free() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let _listener = std::os::unix::net::UnixListener::bind(&paths.endpoint).unwrap();
    let probe = RuntimeProbe { paths: &paths };
    assert_eq!(probe.endpoint().unwrap(), Endpoint::Silent);
    assert_eq!(classify_owner(&probe), OwnerState::Absent);
    let file = crate::daemon::server::open_secure_lock_file(&paths.legacy_lock).unwrap();
    let _held = crate::daemon::server::DaemonLockFile::try_lock(file).unwrap();
    assert!(is_unknown(&classify_owner(&probe)));
}

#[test]
fn row5_free_missing_with_alive_recorded_owner_is_unknown() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_record(10, 100)
        .with_process(10, 100);
    assert!(is_unknown(&classify_owner(&probe)));
}

#[test]
fn row5b_recent_starting_record_is_unknown() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_starting_age_ms(starting_window_ms() - 1);
    assert!(is_unknown(&classify_owner(&probe)));
}

#[test]
fn row5b_is_evaluated_before_row6_even_with_dead_record() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_record(10, 100)
        .with_starting_age_ms(0);
    assert!(is_unknown(&classify_owner(&probe)));
}

#[test]
fn row6_free_missing_without_record_is_absent() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing);
    assert_eq!(classify_owner(&probe), OwnerState::Absent);
}

#[test]
fn row6_free_missing_with_dead_recorded_pid_is_absent() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing).with_record(10, 100);
    assert_eq!(classify_owner(&probe), OwnerState::Absent);
}

#[test]
fn d3_stale_starting_record_is_ignored_and_absent() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_starting_age_ms(starting_window_ms());
    assert_eq!(classify_owner(&probe), OwnerState::Absent);
}

#[test]
fn b_lock_held_with_unreadable_holder_pid_is_unknown() {
    // The record names pid 10 but its start time cannot be read.
    let probe = FakeProbe::new(LockState::Held, Endpoint::Answers).with_record(10, 100);
    assert!(is_unknown(&classify_owner(&probe)));
}

#[test]
fn c_alive_pid_with_different_start_time_and_free_lock_is_absent() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_record(10, 100)
        .with_process(10, 555);
    assert_eq!(classify_owner(&probe), OwnerState::Absent);
}

#[test]
fn row5c_alive_watchdog_of_a_dead_daemon_is_unknown() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_record(10, 100)
        .with_watchdog(20, 200)
        .with_process(20, 200);
    assert!(is_unknown(&classify_owner_with(&probe, true)));
}

#[test]
fn row5c_applies_only_where_a_watchdog_exists() {
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_record(10, 100)
        .with_watchdog(20, 200)
        .with_process(20, 200);
    assert_eq!(classify_owner_with(&probe, false), OwnerState::Absent);
}

#[test]
fn row5c_dead_or_reused_watchdog_pid_is_absent() {
    let dead = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_record(10, 100)
        .with_watchdog(20, 200);
    assert_eq!(classify_owner_with(&dead, true), OwnerState::Absent);
    let reused = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_record(10, 100)
        .with_watchdog(20, 200)
        .with_process(20, 999);
    assert_eq!(classify_owner_with(&reused, true), OwnerState::Absent);
}

#[test]
fn row5c_never_overrides_an_alive_owner() {
    let probe = FakeProbe::new(LockState::Held, Endpoint::Answers)
        .with_record(10, 100)
        .with_process(10, 100)
        .with_watchdog(20, 200)
        .with_process(20, 200);
    assert_eq!(
        classify_owner_with(&probe, true),
        OwnerState::Alive {
            pid: 10,
            start_time: 100
        }
    );
}

#[test]
fn supervisor_identity_needs_both_values() {
    let both = |key: &str| match key {
        SUPERVISOR_PID_ENV => Some("42".to_string()),
        SUPERVISOR_START_ENV => Some("133700".to_string()),
        _ => None,
    };
    assert_eq!(supervisor_identity_from(&both), Some((42, 133700)));
    let pid_only = |key: &str| (key == SUPERVISOR_PID_ENV).then(|| "42".to_string());
    assert_eq!(supervisor_identity_from(&pid_only), None);
    let garbage = |_: &str| Some("x".to_string());
    assert_eq!(supervisor_identity_from(&garbage), None);
}

#[test]
fn owner_record_without_watchdog_fields_still_parses() {
    let record: OwnerRecord =
        serde_json::from_str(r#"{"pid":1,"startTime":2,"generationKey":"g","epoch":3}"#).unwrap();
    assert_eq!(record.supervisor_pid, None);
    assert_eq!(record.supervisor_start_time, None);
    let written = serde_json::to_string(&record).unwrap();
    assert!(!written.contains("supervisor"), "{written}");
}
// ---- runtime helpers, admission lock, admit_and_start ----

use std::cell::Cell;

#[test]
fn generation_key_of_a_staged_executable_is_its_generation_dir() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("daemon-runtime");
    let exe = root.join("2026.1013.2-0a1b2c3d").join("ferryx");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"staged").unwrap();
    assert_eq!(
        generation_key_for(Some(&root), &exe),
        "2026.1013.2-0a1b2c3d"
    );
}

/// An unstaged single-file build (Linux, Windows, an AppImage, a bare macOS `ferryx-cli`) is
/// keyed like the generation it stages: <version>-<first 8 hex of its sha256>, so
/// starting.json names the job it starts.
#[test]
fn generation_key_of_an_unstaged_executable_is_the_key_it_stages() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("app").join("ferryx");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"unstaged build").unwrap();
    let hash: [u8; 32] = Sha256::digest(b"unstaged build").into();
    let expected = crate::daemon::runtime_stage::generation_key(env!("FERRYX_APP_VERSION"), &hash);
    assert_eq!(
        generation_key_for(Some(&dir.path().join("daemon-runtime")), &exe),
        expected
    );
}

/// With no stage source to hash (a macOS app bundle without its helper bundle, an unreadable
/// executable) the key falls back to the package version.
#[test]
fn generation_key_without_a_stage_source_falls_back_to_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("gone").join("ferryx");
    assert_eq!(
        generation_key_for(None, &missing),
        env!("FERRYX_APP_VERSION")
    );
}

fn paths_in(dir: &Path) -> AdmissionPaths {
    AdmissionPaths {
        persistent_lock: None,
        legacy_lock: dir.join("daemon.lock"),
        endpoint: dir.join(if cfg!(unix) {
            "daemon.sock"
        } else {
            "daemon.port"
        }),
        owner: dir.join(OWNER_FILE),
        starting: dir.join(STARTING_FILE),
        admission_lock: dir.join(ADMISSION_LOCK_FILE),
    }
}

struct CountingRunner {
    starts: Cell<u32>,
}

impl StartRunner for CountingRunner {
    fn start(&self) -> Result<(), String> {
        self.starts.set(self.starts.get() + 1);
        Ok(())
    }
}

#[test]
fn atomic_record_round_trips_and_is_private() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(OWNER_FILE);
    let record = OwnerRecord {
        pid: 1,
        start_time: 2,
        generation_key: "gen".to_string(),
        epoch: 3,
        supervisor_pid: Some(4),
        supervisor_start_time: Some(5),
        audit_session_id: Some(100_002),
        continuity: false,
    };
    write_record_atomic(&path, &record).unwrap();
    assert_eq!(read_record::<OwnerRecord>(&path).unwrap(), Some(record));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let leftovers: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp file must be renamed away");
}

#[test]
fn malformed_record_is_an_error_and_missing_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(OWNER_FILE);
    assert_eq!(read_record::<OwnerRecord>(&path).unwrap(), None);
    fs::write(&path, b"{not json").unwrap();
    assert!(read_record::<OwnerRecord>(&path).is_err());
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn own_process_start_time_is_readable_and_stable() {
    let pid = std::process::id();
    let first = process_start_time(pid).expect("own start time");
    assert_eq!(process_start_time(pid), Some(first));
}

#[cfg(feature = "local-split-qa")]
mod qa_probe_fault_tests {
    use super::super::qa_probe_fault::{arm_on_this_thread, ProbeFault, PROBE_FAULT_ENV};
    use super::*;

    fn held_alive_owner(dir: &Path) -> (AdmissionPaths, crate::daemon::server::DaemonLockFile) {
        let paths = paths_in(dir);
        let file = crate::daemon::server::open_secure_lock_file(&paths.legacy_lock).unwrap();
        let held = crate::daemon::server::DaemonLockFile::try_lock(file).unwrap();
        publish_owner(&paths, "gen", 9, None).unwrap();
        (paths, held)
    }

    #[test]
    fn force_fallback_needs_exactly_one() {
        use super::super::qa_probe_fault::force_fallback_from;
        assert!(force_fallback_from(Some("1")));
        assert!(force_fallback_from(Some(" 1 ")));
        assert!(!force_fallback_from(None));
        assert!(!force_fallback_from(Some("0")));
        assert!(!force_fallback_from(Some("true")));
    }

    #[test]
    fn probe_fault_names_parse_and_round_trip() {
        for name in ["inspect-denied", "start-time-mismatch", "record-unreadable"] {
            assert_eq!(ProbeFault::parse(name).unwrap().as_str(), name);
        }
        assert_eq!(ProbeFault::parse("bogus"), None);
    }

    /// Each fault turns an Alive owner into a typed Unknown naming the fault, and only for
    /// the one classification it was applied to.
    #[test]
    fn each_fault_yields_unknown_once_then_clears() {
        for fault in [
            ProbeFault::InspectDenied,
            ProbeFault::StartTimeMismatch,
            ProbeFault::RecordUnreadable,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (paths, _held) = held_alive_owner(dir.path());
            let probe = RuntimeProbe { paths: &paths };
            arm_on_this_thread(fault);
            match classify_owner(&probe) {
                OwnerState::Unknown { reason } => {
                    let tag = format!("{PROBE_FAULT_ENV}={}", fault.as_str());
                    assert!(reason.contains(&tag), "{reason}");
                    assert!(format!(
                        "{:?}",
                        OwnerState::Unknown {
                            reason: reason.clone()
                        }
                    )
                    .contains(fault.as_str()));
                }
                other => panic!("{fault:?} must classify Unknown, got {other:?}"),
            }
            assert!(
                matches!(classify_owner(&probe), OwnerState::Alive { pid, .. } if pid == std::process::id()),
                "{fault:?} must apply to one classification only"
            );
        }
    }

    #[test]
    fn no_fault_leaves_classification_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, _held) = held_alive_owner(dir.path());
        assert!(matches!(
            classify_owner(&RuntimeProbe { paths: &paths }),
            OwnerState::Alive { .. }
        ));
    }
}

#[test]
fn runtime_probe_on_empty_dir_is_absent() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    assert_eq!(
        classify_owner(&RuntimeProbe { paths: &paths }),
        OwnerState::Absent
    );
}

#[test]
fn runtime_probe_sees_held_lock_and_live_owner_as_alive() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let file = crate::daemon::server::open_secure_lock_file(&paths.legacy_lock).unwrap();
    let _held = crate::daemon::server::DaemonLockFile::try_lock(file).unwrap();
    publish_owner(&paths, "gen", 9, None).unwrap();
    assert!(matches!(
        classify_owner(&RuntimeProbe { paths: &paths }),
        OwnerState::Alive { pid, .. } if pid == std::process::id()
    ));
}

#[test]
fn publish_owner_clears_starting_record() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    write_record_atomic(
        &paths.starting,
        &StartingRecord {
            launcher_pid: 1,
            launcher_start_time: 1,
            generation_key: "gen".to_string(),
            started_at_unix_ms: unix_now_ms(),
        },
    )
    .unwrap();
    publish_owner(&paths, "gen", 1, None).unwrap();
    assert!(!paths.starting.exists());
    assert!(paths.owner.exists());
}

#[test]
fn admission_lock_times_out_as_busy_without_starting() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let _held = acquire_admission_lock(&paths.admission_lock, Duration::ZERO).unwrap();
    let runner = CountingRunner {
        starts: Cell::new(0),
    };
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing);
    let result = admit_and_start(
        &paths,
        &probe,
        &runner,
        "gen",
        Duration::from_millis(100),
        Duration::ZERO,
    );
    assert!(matches!(result, Err(AdmissionError::Busy(_))));
    assert_eq!(runner.starts.get(), 0);
}

#[test]
fn c_admit_starts_exactly_once_for_reused_pid() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let runner = CountingRunner {
        starts: Cell::new(0),
    };
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing)
        .with_record(10, 100)
        .with_process(10, 555);
    let result = admit_and_start(
        &paths,
        &probe,
        &runner,
        "gen",
        Duration::ZERO,
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(result, Admission::Started { ready: false });
    assert_eq!(runner.starts.get(), 1);
    assert!(
        paths.starting.exists(),
        "a timed-out start leaves starting.json"
    );
}

#[test]
fn b_admit_never_starts_for_unknown_or_alive_owner() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let runner = CountingRunner {
        starts: Cell::new(0),
    };
    let unknown = FakeProbe::new(LockState::Held, Endpoint::Answers).with_record(10, 100);
    let alive = FakeProbe::new(LockState::Held, Endpoint::Answers)
        .with_record(10, 100)
        .with_process(10, 100);
    for probe in [&unknown, &alive] {
        let result = admit_and_start(
            &paths,
            probe,
            &runner,
            "gen",
            Duration::ZERO,
            Duration::ZERO,
        )
        .unwrap();
        assert!(matches!(result, Admission::NotStarted(_)));
    }
    assert_eq!(runner.starts.get(), 0);
    assert!(!paths.starting.exists());
}

// ---- (d) two real processes race for admission ----

const RACE_DIR_ENV: &str = "FERRYX_TEST_ADMISSION_RACE_DIR";
const RACE_CALLER_ENV: &str = "FERRYX_TEST_ADMISSION_RACE_CALLER";
const FAKE_DAEMON_ENV: &str = "FERRYX_TEST_ADMISSION_FAKE_DAEMON";
const RACE_TEST: &str = "daemon::owner_admission::tests::d_two_processes_race_and_start_once";
const FAKE_DAEMON_TEST: &str = "daemon::owner_admission::tests::d_fake_daemon_entry";
const BARRIER_WAIT: Duration = Duration::from_secs(60);

fn wait_for_file(path: &Path) {
    let until = Instant::now() + BARRIER_WAIT;
    while !path.exists() {
        assert!(
            Instant::now() < until,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn test_binary_command(test_name: &str) -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", test_name, "--nocapture", "--test-threads=1"]);
    command
}

/// Appends one line per start and launches a fake daemon in its own process.
struct FakeDaemonRunner {
    dir: PathBuf,
}

impl StartRunner for FakeDaemonRunner {
    fn start(&self) -> Result<(), String> {
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("starts.log"))
            .map_err(|error| error.to_string())?;
        writeln!(log, "start by {}", std::process::id()).map_err(|error| error.to_string())?;
        test_binary_command(FAKE_DAEMON_TEST)
            .env(FAKE_DAEMON_ENV, &self.dir)
            .env_remove(RACE_DIR_ENV)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// Fake daemon: takes the daemon lock and publishes owner.json only after release appears,
/// then stays alive until stop appears. A no-op when run as an ordinary test.
#[test]
fn d_fake_daemon_entry() {
    let Some(dir) = std::env::var_os(FAKE_DAEMON_ENV).map(PathBuf::from) else {
        return;
    };
    let paths = paths_in(&dir);
    wait_for_file(&dir.join("release"));
    let file = crate::daemon::server::open_secure_lock_file(&paths.legacy_lock).unwrap();
    let _held = crate::daemon::server::DaemonLockFile::try_lock(file).unwrap();
    publish_owner(&paths, "gen", 1, None).unwrap();
    wait_for_file(&dir.join("stop"));
}

fn run_race_caller(dir: &Path, caller: &str) {
    let paths = paths_in(dir);
    fs::write(dir.join(format!("ready-{caller}")), b"").unwrap();
    // Barrier immediately before admission-lock acquisition.
    wait_for_file(&dir.join("go"));
    let runner = FakeDaemonRunner {
        dir: dir.to_path_buf(),
    };
    let outcome = admit_and_start(
        &paths,
        &RuntimeProbe { paths: &paths },
        &runner,
        "gen",
        Duration::from_secs(60),
        Duration::from_secs(60),
    );
    let text = match outcome {
        Ok(Admission::Started { ready }) => format!("started ready={ready}"),
        Ok(Admission::NotStarted(OwnerState::Alive { .. })) => "not-started alive".to_string(),
        Ok(Admission::NotStarted(OwnerState::Unknown { reason })) => {
            format!("not-started unknown {reason}")
        }
        Ok(Admission::NotStarted(OwnerState::Absent)) => "not-started absent".to_string(),
        Err(error) => format!("error {error}"),
    };
    write_record_atomic(&dir.join(format!("outcome-{caller}.json")), &text).unwrap();
}

#[test]
fn d_two_processes_race_and_start_once() {
    if let Some(dir) = std::env::var_os(RACE_DIR_ENV).map(PathBuf::from) {
        let caller = std::env::var(RACE_CALLER_ENV).unwrap();
        run_race_caller(&dir, &caller);
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let mut children: Vec<_> = ["one", "two"]
        .into_iter()
        .map(|caller| {
            test_binary_command(RACE_TEST)
                .env(RACE_DIR_ENV, dir.path())
                .env(RACE_CALLER_ENV, caller)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    wait_for_file(&dir.path().join("ready-one"));
    wait_for_file(&dir.path().join("ready-two"));
    fs::write(dir.path().join("go"), b"").unwrap();

    // Delayed startup: the fake daemon only takes its lock once a start is recorded.
    wait_for_file(&dir.path().join("starts.log"));
    fs::write(dir.path().join("release"), b"").unwrap();

    for child in &mut children {
        assert!(child.wait().unwrap().success(), "race caller failed");
    }
    fs::write(dir.path().join("stop"), b"").unwrap();

    let starts = fs::read_to_string(dir.path().join("starts.log")).unwrap();
    assert_eq!(starts.lines().count(), 1, "exactly one start: {starts}");

    let outcomes: Vec<String> = ["one", "two"]
        .iter()
        .map(|caller| {
            read_record(&dir.path().join(format!("outcome-{caller}.json")))
                .unwrap()
                .unwrap()
        })
        .collect();
    let started = outcomes
        .iter()
        .filter(|text| text.starts_with("started"))
        .count();
    assert_eq!(started, 1, "outcomes: {outcomes:?}");
    let other = outcomes
        .iter()
        .find(|text| !text.starts_with("started"))
        .unwrap();
    assert!(
        other == "not-started alive" || other.contains("is pending"),
        "the second caller must classify via row 2 or row 5b: {other}"
    );
}

#[test]
fn f_fallback_spawn_is_refused_for_alive_owner() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let probe = FakeProbe::new(LockState::Held, Endpoint::Answers)
        .with_record(10, 100)
        .with_process(10, 100);
    let admitted = admit(&paths, &probe, "gen", Duration::ZERO).unwrap();
    assert!(matches!(
        admitted,
        Admit::Refuse(OwnerState::Alive { pid: 10, .. })
    ));
    assert!(
        !paths.starting.exists(),
        "a refused admission records no pending start"
    );
}

#[test]
fn admit_records_pending_start_only_for_absent_owner() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing);
    let admitted = admit(&paths, &probe, "gen", Duration::ZERO).unwrap();
    assert!(matches!(admitted, Admit::Start(_)));
    let starting: StartingRecord = read_record(&paths.starting).unwrap().unwrap();
    assert_eq!(starting.launcher_pid, std::process::id());
    assert_eq!(starting.started_at_unix_ms, NOW_MS);
}

#[derive(Default)]
struct RecordingOps {
    starts: Cell<u32>,
    registrations: Cell<u32>,
    migrations: std::cell::RefCell<Vec<OwnerState>>,
}

/// todo 8: a committed successor whose owner.json publication fails for the first 3
/// attempts keeps serving while classify_owner reports Unknown (locks held + a record
/// naming a dead predecessor, row 3) and admission starts nothing; the 4th attempt
/// publishes and the probe reports Alive with this pid. Each retry tick is an event the
/// test releases, never a sleep.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_publication_retries_until_published_and_admits_nothing_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    // Inherited locks: held by this process. The record names a dead predecessor.
    let _locks = crate::daemon::server::acquire_daemon_locks(None, &paths.legacy_lock).unwrap();
    write_record_atomic(
        &paths.owner,
        &OwnerRecord {
            pid: u32::MAX - 7,
            start_time: 1,
            generation_key: "gen-predecessor".into(),
            epoch: 1,
            supervisor_pid: None,
            supervisor_start_time: None,
            audit_session_id: None,
            continuity: false,
        },
    )
    .unwrap();

    let (tick_tx, tick_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let tick_rx = std::sync::Arc::new(tokio::sync::Mutex::new(tick_rx));
    let (attempt_tx, mut attempts) = tokio::sync::mpsc::unbounded_channel::<u32>();
    let failures = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(3));
    let publisher = {
        let paths = paths.clone();
        let failures = failures.clone();
        let tick_rx = tick_rx.clone();
        tokio::spawn(async move {
            let mut attempt = 0u32;
            publish_owner_until_published(
                || {
                    attempt += 1;
                    let _ = attempt_tx.send(attempt);
                    let mut left = failures.load(std::sync::atomic::Ordering::SeqCst);
                    let failing = loop {
                        let Some(next) = left.checked_sub(1) else {
                            break false;
                        };
                        match failures.compare_exchange_weak(
                            left,
                            next,
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                        ) {
                            Ok(_) => break true,
                            Err(current) => left = current,
                        }
                    };
                    let paths = paths.clone();
                    async move {
                        if failing {
                            Err("injected owner.json failure".to_string())
                        } else {
                            publish_owner(&paths, "gen-successor", 2, None)
                        }
                    }
                },
                || -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                    let tick_rx = tick_rx.clone();
                    Box::pin(async move {
                        let _ = tick_rx.lock().await.recv().await;
                    })
                },
            )
            .await
        })
    };

    for failed in 1..=3u32 {
        assert_eq!(attempts.recv().await, Some(failed));
        let probe = RuntimeProbe { paths: &paths };
        assert!(
            matches!(classify_owner(&probe), OwnerState::Unknown { .. }),
            "attempt {failed}: an unpublished successor must classify Unknown"
        );
        let ops = RecordingOps::default();
        ensure_if_absent_with(&paths, &probe, &ops, Duration::ZERO, Duration::ZERO).unwrap();
        assert_eq!(
            ops.starts.get(),
            0,
            "attempt {failed}: a start was admitted"
        );
        tick_tx.send(()).unwrap();
    }
    assert_eq!(attempts.recv().await, Some(4));
    assert_eq!(publisher.await.unwrap(), 4);
    let probe = RuntimeProbe { paths: &paths };
    let pid = std::process::id();
    assert!(
        matches!(classify_owner(&probe), OwnerState::Alive { pid: alive, .. } if alive == pid),
        "the 4th attempt must publish this daemon as the Alive owner"
    );
}

impl SupervisorOps for RecordingOps {
    fn start_absent_owner(&self) -> Result<bool, String> {
        self.starts.set(self.starts.get() + 1);
        Ok(true)
    }
    fn migrate_legacy_job(&self, owner: &OwnerState) -> Result<(), String> {
        self.migrations.borrow_mut().push(owner.clone());
        Ok(())
    }
    fn reconcile_login_registration(&self) -> Result<(), String> {
        self.registrations.set(self.registrations.get() + 1);
        Ok(())
    }
}

#[test]
fn e_gui_setup_with_alive_owner_only_reconciles_registration() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let ops = RecordingOps::default();
    let probe = FakeProbe::new(LockState::Held, Endpoint::Answers)
        .with_record(10, 100)
        .with_process(10, 100);
    let started =
        ensure_if_absent_with(&paths, &probe, &ops, Duration::ZERO, Duration::ZERO).unwrap();
    assert!(!started);
    assert_eq!(
        ops.starts.get(),
        0,
        "an alive owner's job is never started or reloaded"
    );
    assert_eq!(ops.registrations.get(), 1);
    assert_eq!(
        *ops.migrations.borrow(),
        [OwnerState::Alive {
            pid: 10,
            start_time: 100
        }],
        "the legacy job is migrated once, for the alive owner"
    );
    assert!(!paths.starting.exists());
}

#[test]
fn e_gui_setup_with_unknown_owner_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let ops = RecordingOps::default();
    let probe = FakeProbe::new(LockState::Free, Endpoint::Answers);
    assert!(!ensure_if_absent_with(&paths, &probe, &ops, Duration::ZERO, Duration::ZERO).unwrap());
    assert_eq!(ops.starts.get(), 0);
    assert_eq!(ops.registrations.get(), 1);
}

#[test]
fn gui_setup_with_absent_owner_starts_once() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let ops = RecordingOps::default();
    let probe = FakeProbe::new(LockState::Free, Endpoint::Missing);
    assert!(ensure_if_absent_with(&paths, &probe, &ops, Duration::ZERO, Duration::ZERO).unwrap());
    assert_eq!(ops.starts.get(), 1);
    assert_eq!(ops.registrations.get(), 1);
}

#[test]
fn a_silent_endpoint_with_held_lock_issues_no_start() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let runner = CountingRunner {
        starts: Cell::new(0),
    };
    let probe = FakeProbe::new(LockState::Held, Endpoint::Silent);
    let result = admit_and_start(
        &paths,
        &probe,
        &runner,
        "gen",
        Duration::ZERO,
        Duration::ZERO,
    )
    .unwrap();
    assert!(matches!(
        result,
        Admission::NotStarted(OwnerState::Unknown { .. })
    ));
    assert_eq!(runner.starts.get(), 0);
}

/// Records the order of supervisor operations and whether admission.lock was held during the
/// legacy migration (another handle must fail to take it).
struct OrderingOps {
    admission_lock: PathBuf,
    events: std::cell::RefCell<Vec<String>>,
    fail_migration: bool,
}

impl SupervisorOps for OrderingOps {
    fn start_absent_owner(&self) -> Result<bool, String> {
        self.events.borrow_mut().push("start".to_string());
        Ok(true)
    }
    fn migrate_legacy_job(&self, owner: &OwnerState) -> Result<(), String> {
        let held = matches!(
            acquire_admission_lock(&self.admission_lock, Duration::ZERO),
            Err(AdmissionError::Busy(_))
        );
        let kind = match owner {
            OwnerState::Alive { .. } => "alive",
            OwnerState::Unknown { .. } => "unknown",
            OwnerState::Absent => "absent",
        };
        self.events
            .borrow_mut()
            .push(format!("migrate:{kind}:locked={held}"));
        if self.fail_migration {
            return Err("legacy migration failed".to_string());
        }
        Ok(())
    }
    fn reconcile_login_registration(&self) -> Result<(), String> {
        self.events.borrow_mut().push("register".to_string());
        Ok(())
    }
}

/// Todo 14: the legacy job is migrated exactly once per GUI setup, under admission.lock, with
/// the owner that lock's classification produced; it precedes any start, and a failed
/// migration never blocks the newest generation's start or login registration.
#[test]
fn legacy_migration_runs_under_admission_with_the_classified_owner() {
    let cases: Vec<(FakeProbe, Vec<&str>)> = vec![
        (
            FakeProbe::new(LockState::Held, Endpoint::Answers)
                .with_record(10, 100)
                .with_process(10, 100),
            vec!["migrate:alive:locked=true", "register"],
        ),
        (
            FakeProbe::new(LockState::Free, Endpoint::Answers),
            vec!["migrate:unknown:locked=true", "register"],
        ),
        (
            FakeProbe::new(LockState::Free, Endpoint::Missing),
            vec!["migrate:absent:locked=true", "start", "register"],
        ),
    ];
    for fail_migration in [false, true] {
        for (probe, expected) in &cases {
            let dir = tempfile::tempdir().unwrap();
            let paths = paths_in(dir.path());
            let ops = OrderingOps {
                admission_lock: paths.admission_lock.clone(),
                events: Default::default(),
                fail_migration,
            };
            let started =
                ensure_if_absent_with(&paths, probe, &ops, Duration::ZERO, Duration::ZERO).unwrap();
            assert_eq!(started, expected.contains(&"start"));
            assert_eq!(
                *ops.events.borrow(),
                *expected,
                "fail_migration={fail_migration}"
            );
            assert!(
                acquire_admission_lock(&paths.admission_lock, Duration::ZERO).is_ok(),
                "admission.lock is released after GUI setup"
            );
        }
    }
}

#[test]
fn stale_gui_session_takeover_requires_live_gui_candidate_and_different_audit_session() {
    let owner = OwnerRecord {
        pid: 4451,
        start_time: 100,
        generation_key: "2026.1228.1-25f6f80a".into(),
        epoch: 1,
        supervisor_pid: None,
        supervisor_start_time: None,
        audit_session_id: Some(100_002),
        continuity: false,
    };

    // Different audit session + live GUI candidate -> hand over.
    assert!(should_take_over_stale_gui_session(
        &owner,
        9999,
        Some(100_003),
        true
    ));
    // Non-GUI candidate (SSH/cron/background) -> never steal.
    assert!(!should_take_over_stale_gui_session(
        &owner,
        9999,
        Some(100_003),
        false
    ));
    // Same audit session -> duplicate launch must not take over.
    assert!(!should_take_over_stale_gui_session(
        &owner,
        9999,
        Some(100_002),
        true
    ));
    // Same pid -> never take over from self.
    assert!(!should_take_over_stale_gui_session(
        &owner,
        4451,
        Some(100_003),
        true
    ));
    // Missing audit_session_id on candidate or older owner.json -> never take over.
    assert!(!should_take_over_stale_gui_session(
        &owner, 9999, None, true
    ));
    let legacy_owner = OwnerRecord {
        audit_session_id: None,
        ..owner
    };
    assert!(!should_take_over_stale_gui_session(
        &legacy_owner,
        9999,
        Some(100_003),
        true
    ));
}

#[test]
fn legacy_owner_record_json_without_audit_session_id_deserializes_as_none() {
    let raw = r#"{"pid":10,"startTime":20,"generationKey":"gen-old","epoch":2}"#;
    let parsed: OwnerRecord = serde_json::from_str(raw).expect("legacy owner.json parses");
    assert_eq!(parsed.audit_session_id, None);
    assert_eq!(parsed.pid, 10);
}
