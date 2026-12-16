//! PTY fd handoff against a **real** `ferryx-ptykeeper` process: role transitions over the real
//! socket, and a crash-chaos run in which the acquiring "daemon" (a re-executed copy of this test
//! binary driving the shipped [`HandoffClient`]/[`DirectPty`] reader) is `SIGKILL`ed at random
//! points of a sequence-numbered output burst.
//!
//! ```text
//! cargo test --manifest-path crates/ferryx-ptykeeper/Cargo.toml --test fd_handoff_acceptance -- --nocapture
//! ```

#![cfg(unix)]

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ferryx_ptykeeper::handoff::{DirectPty, DirectRead, HandoffClient};
use ferryx_ptykeeper::protocol::{self, Frame, Kind};
use ferryx_ptykeeper::server::base64_encode;
use serde_json::{json, Value};

const KEEPER_BIN: &str = env!("CARGO_BIN_EXE_ferryx-ptykeeper");
const WAIT: Duration = Duration::from_secs(60);
const ROLE_ENV: &str = "FXKP_HANDOFF_TEST_ROLE";

struct Keeper {
    _runtime: tempfile::TempDir,
    runtime: PathBuf,
    child: Child,
    control: UnixStream,
    next_seq: u64,
    epoch: u64,
}

impl Keeper {
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("runtime dir");
        let runtime = dir.path().canonicalize().expect("canonical runtime dir");
        let child = Command::new(KEEPER_BIN)
            .env("FERRYX_RUNTIME_DIR", &runtime)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn the real keeper");
        let socket = runtime.join("keeper.sock");
        let deadline = Instant::now() + WAIT;
        let control = loop {
            match UnixStream::connect(&socket) {
                Ok(stream) => break stream,
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "keeper never bound {}: {error}",
                        socket.display()
                    );
                    std::thread::yield_now();
                }
            }
        };
        control.set_read_timeout(Some(WAIT)).unwrap();
        let mut keeper = Self {
            _runtime: dir,
            runtime,
            child,
            control,
            next_seq: 1,
            epoch: 2,
        };
        let hello = keeper.call(
            Kind::Hello,
            json!({ "protocolMajor": ferryx_ptykeeper::PROTOCOL_MAJOR }),
        );
        let capabilities = hello.payload["capabilities"].to_string();
        assert!(
            capabilities.contains(ferryx_ptykeeper::CAPABILITY_FD_HANDOFF),
            "{capabilities}"
        );
        keeper
    }

    fn socket(&self) -> PathBuf {
        self.runtime.join("keeper.sock")
    }

    /// One request; its answer, or its run's first frame for `REPLAY` (callers read the rest).
    fn send(&mut self, kind: Kind, payload: Value) -> String {
        let seq = self.next_seq;
        self.next_seq += 1;
        let request_id = format!("{seq:0>36}");
        protocol::send_frame(
            self.control.as_raw_fd(),
            &Frame::new(kind, request_id.clone(), seq, payload),
        )
        .expect("send");
        request_id
    }

    fn call(&mut self, kind: Kind, payload: Value) -> Frame {
        let request_id = self.send(kind, payload);
        let reply = protocol::recv_frame(self.control.as_raw_fd()).expect("reply");
        assert_eq!(reply.request_id, request_id, "{reply:?}");
        reply
    }

    fn spawn(&mut self, session_id: &str, argv: Vec<String>, env: Value) {
        let ack = self.call(
            Kind::Spawn,
            json!({
                "sessionId": session_id,
                "requestId": format!("{session_id}-spawn"),
                "argv": argv,
                "env": env,
                "cols": 120,
                "rows": 40,
                "epoch": 1,
            }),
        );
        assert_eq!(ack.kind, Kind::SpawnAck, "{ack:?}");
        let attach = self.call(
            Kind::Attach,
            json!({ "sessionId": session_id, "epoch": 2, "afterSequence": 0 }),
        );
        assert_eq!(attach.kind, Kind::AttachAck, "{attach:?}");
    }

    fn head(&mut self, session_id: &str) -> u64 {
        let ack = self.call(
            Kind::Head,
            json!({ "sessionId": session_id, "epoch": self.epoch }),
        );
        ack.payload["sequenceOffset"].as_u64().expect("head")
    }

    fn write(&mut self, session_id: &str, bytes: &[u8]) {
        let ack = self.call(
            Kind::Write,
            json!({ "sessionId": session_id, "epoch": self.epoch, "data": base64_encode(bytes) }),
        );
        assert_eq!(ack.kind, Kind::Write, "{ack:?}");
    }

    /// Every byte the keeper serves from `from` (one `REPLAY` run), or the gap it answers.
    fn replay(&mut self, session_id: &str, from: u64) -> Result<Vec<u8>, u64> {
        let request_id = self.send(
            Kind::Replay,
            json!({ "sessionId": session_id, "epoch": self.epoch, "fromSequence": from }),
        );
        let mut data = Vec::new();
        loop {
            let frame = protocol::recv_frame(self.control.as_raw_fd()).expect("replay frame");
            assert_eq!(frame.request_id, request_id, "{frame:?}");
            match frame.kind {
                Kind::ReplayChunk => {
                    data.extend(decode(frame.payload["data"].as_str().unwrap_or_default()))
                }
                Kind::ReplayEnd => return Ok(data),
                Kind::ReplayGapEvent => {
                    return Err(frame.payload["offset"].as_u64().expect("gap offset"))
                }
                other => panic!("REPLAY answered {other:?}: {frame:?}"),
            }
        }
    }

    /// Waits until the keeper serves `needle` somewhere at or after `from`.
    fn await_output(&mut self, session_id: &str, from: u64, needle: &[u8]) {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Ok(data) = self.replay(session_id, from) {
                if data.windows(needle.len()).any(|window| window == needle) {
                    return;
                }
            }
            assert!(
                Instant::now() < deadline,
                "{:?} never reached the keeper's log",
                String::from_utf8_lossy(needle)
            );
            std::thread::yield_now();
        }
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn decode(text: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
    for byte in text.bytes() {
        let Some(value) = ALPHABET.iter().position(|entry| *entry == byte) else {
            continue;
        };
        acc = (acc << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn read_until(pty: &mut DirectPty, needle: &[u8]) -> Vec<u8> {
    let deadline = Instant::now() + WAIT;
    let mut seen = Vec::new();
    while !seen.windows(needle.len()).any(|window| window == needle) {
        assert!(
            Instant::now() < deadline,
            "the direct reader never saw {:?}",
            String::from_utf8_lossy(needle)
        );
        match pty
            .read_once(&[], Some(Duration::from_millis(200)))
            .expect("read")
        {
            DirectRead::Data { bytes, .. } => seen.extend(bytes),
            DirectRead::Idle => {}
            other => panic!("direct reader ended: {other:?}"),
        }
    }
    seen
}

fn acquire_with_retry(socket: &Path, session_id: &str) -> (HandoffClient, DirectPty) {
    let deadline = Instant::now() + WAIT;
    loop {
        let mut client = HandoffClient::connect(socket).expect("handoff connection");
        assert!(client.supports_handoff());
        match client.acquire(session_id, 2) {
            Ok(pty) => return (client, pty),
            // The previous holder's connection is still being torn down by the keeper.
            Err(error)
                if error.code() == Some("PTY_HANDOFF_REFUSED") && Instant::now() < deadline =>
            {
                std::thread::yield_now();
            }
            Err(error) => panic!("acquire failed: {error}"),
        }
    }
}

#[test]
fn acquire_release_and_eof_move_the_pty_between_keeper_and_daemon() {
    let mut keeper = Keeper::start();
    keeper.spawn(
        "s1",
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf BEFORE; exec cat".into(),
        ],
        json!({}),
    );
    keeper.await_output("s1", 0, b"BEFORE");

    let socket = keeper.socket();
    let mut daemon = HandoffClient::connect(&socket).expect("connect");
    let mut pty = daemon.acquire("s1", 2).expect("acquire");
    let logged = pty.log().read(0, 1024).expect("the log is readable");
    assert!(
        logged.data.starts_with(b"BEFORE"),
        "output the keeper wrote is visible to the acquirer"
    );

    let mut rival = HandoffClient::connect(&socket).expect("connect");
    let refused = rival
        .acquire("s1", 2)
        .expect_err("a second acquire is refused");
    assert_eq!(refused.code(), Some("PTY_HANDOFF_REFUSED"));
    assert_eq!(
        HandoffClient::connect(&socket)
            .unwrap()
            .acquire("s1", 1)
            .expect_err("stale epoch")
            .code(),
        Some("EPOCH_MISMATCH")
    );

    let head_before = keeper.head("s1");
    keeper.write("s1", b"ping\n");
    read_until(&mut pty, b"ping");
    assert!(
        keeper.head("s1") > head_before,
        "the daemon's reads land in the keeper's log"
    );
    keeper.await_output("s1", head_before, b"ping");

    pty.stop_writing();
    assert!(
        !daemon.release("s1").expect("release"),
        "a clean release writes no gap"
    );
    let head = keeper.head("s1");
    keeper.write("s1", b"pong\n");
    keeper.await_output("s1", head, b"pong");

    // Acquired by a connection that then vanishes: the keeper takes the PTY back on EOF.
    let (doomed, doomed_pty) = acquire_with_retry(&socket, "s1");
    drop(doomed_pty);
    drop(doomed);
    let head = keeper.head("s1");
    keeper.write("s1", b"after-eof\n");
    keeper.await_output("s1", head, b"after-eof");
    let (_again, mut again) = acquire_with_retry(&socket, "s1");
    keeper.write("s1", b"reacquired\n");
    read_until(&mut again, b"reacquired");

    // A newer attach supersedes the holder: its writer is fenced and the keeper reads again.
    let attach = keeper.call(
        Kind::Attach,
        json!({ "sessionId": "s1", "epoch": 3, "afterSequence": 0 }),
    );
    assert_eq!(attach.kind, Kind::AttachAck, "{attach:?}");
    keeper.epoch = 3;
    let head = keeper.head("s1");
    keeper.write("s1", b"superseded\n");
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(
            Instant::now() < deadline,
            "the superseded reader was never fenced"
        );
        match again
            .read_once(&[], Some(Duration::from_millis(200)))
            .expect("read")
        {
            DirectRead::Fenced => break,
            DirectRead::Data { bytes, .. } => panic!("a superseded reader published {bytes:?}"),
            DirectRead::Idle => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    keeper.await_output("s1", head, b"superseded");
}

/// Relinquishing every acquired PTY moves the sessions out of the keeper for good: the children keep
/// running and answer through the masters the caller now holds, `RETIRE` is refused while one session
/// is still the keeper's, and once none is, the real binary exits 0 and removes its socket.
#[test]
fn relinquished_sessions_outlive_a_retired_keeper() {
    let mut keeper = Keeper::start();
    let ids = ["r1", "r2", "r3"];
    for id in ids {
        keeper.spawn(
            id,
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf READY; exec cat".into(),
            ],
            json!({}),
        );
        keeper.await_output(id, 0, b"READY");
    }
    let listed = keeper.call(Kind::OwnershipQuery, json!({}));
    let pids: Vec<u32> = ids
        .iter()
        .map(|id| {
            listed.payload["sessions"]
                .as_array()
                .expect("session list")
                .iter()
                .find(|session| session["id"] == *id)
                .and_then(|session| session["pid"].as_u64())
                .expect("session pid") as u32
        })
        .collect();

    let socket = keeper.socket();
    let mut daemon = HandoffClient::connect(&socket).expect("connect");
    assert!(
        daemon.supports_retire(),
        "the keeper advertises keeper-retire-v1"
    );
    let mut masters = Vec::new();
    for id in ids {
        let pty = daemon.acquire(id, 2).expect("acquire");
        masters.push(pty.into_master());
        daemon.relinquish(id).expect("relinquish");
        if masters.len() < ids.len() {
            let refused = HandoffClient::connect(&socket)
                .unwrap()
                .retire()
                .expect_err("a keeper that still owns a session refuses to retire");
            assert_eq!(refused.code(), Some("RETIRE_REFUSED"));
        }
    }
    let listed = keeper.call(Kind::OwnershipQuery, json!({}));
    assert_eq!(
        listed.payload["sessions"].as_array().map(Vec::len),
        Some(0),
        "relinquished sessions are no longer the keeper's: {listed:?}"
    );

    daemon.retire().expect("an empty keeper accepts RETIRE");
    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = keeper.child.try_wait().expect("wait") {
            break status;
        }
        assert!(Instant::now() < deadline, "the retired keeper never exited");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "a retired keeper exits 0: {status:?}");
    assert!(!socket.exists(), "the retired keeper removed its socket");

    for (pid, master) in pids.iter().zip(&masters) {
        assert_eq!(
            unsafe { libc::kill(*pid as libc::pid_t, 0) },
            0,
            "child {pid} outlived the keeper"
        );
        let fd = master.as_raw_fd();
        let line = b"still-here\n";
        assert_eq!(
            unsafe { libc::write(fd, line.as_ptr().cast(), line.len()) },
            line.len() as isize
        );
        let deadline = Instant::now() + WAIT;
        let mut seen = Vec::new();
        while !seen.windows(10).any(|window| window == b"still-here") {
            assert!(Instant::now() < deadline, "child {pid} never answered");
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut poll, 1, 200) } > 0 {
                let mut buffer = [0u8; 256];
                let n = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
                assert!(n > 0, "the master reported EOF for child {pid}");
                seen.extend_from_slice(&buffer[..n as usize]);
            }
        }
    }
    for pid in pids {
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
}

/// One kill point per reader generation.
const KILLS: usize = 20;
/// Target burst rate of the generator.
const BURST_BYTES_PER_SEC: u64 = 50 * 1024 * 1024;

/// The chaos run: every byte a reader generation published is either delivered to the "GUI" once,
/// in order, or covered by one explicit gap per kill.
///
/// Each reader generation is this test binary re-executed with [`ROLE_ENV`]=`reader`: it acquires
/// the PTY, first replays the shared log from the offset the GUI had reached (the recovery a
/// restarted daemon performs), then reads the PTY directly, appending every published record or gap
/// to its own file with one `write` per record, exactly the order a daemon would forward them. The
/// parent kills it with `SIGKILL` after a random delay, keeps only the whole records it wrote, and
/// starts the next generation from there.
#[test]
fn killing_the_acquiring_reader_at_random_points_never_duplicates_and_gaps_at_most_once_per_kill() {
    let mut keeper = Keeper::start();
    let exe = std::env::current_exe().expect("test binary");
    let argv = vec![
        exe.to_string_lossy().into_owned(),
        "chaos_role_entry".into(),
        "--exact".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
    ];
    keeper.spawn("burst", argv.clone(), json!({ ROLE_ENV: "generator" }));
    let socket = keeper.socket();
    let records_dir = tempfile::tempdir().expect("records dir");

    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        | 1;
    let mut stream: Vec<Record> = Vec::new();
    let mut visible_end = 0u64;
    let started = Instant::now();
    for generation in 0..=KILLS {
        let path = records_dir.path().join(format!("gen-{generation}"));
        let mut reader = Command::new(&exe)
            .args(&argv[1..])
            .env(ROLE_ENV, "reader")
            .env("FXKP_SOCKET", &socket)
            .env("FXKP_FROM", visible_end.to_string())
            .env("FXKP_RECORDS", &path)
            .stdout(Stdio::null())
            .spawn()
            .expect("start a reader generation");
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        // The kill point is the behaviour under test, so the delay is the input, not a wait.
        std::thread::sleep(Duration::from_millis(30 + seed % 120));
        reader.kill().expect("SIGKILL the reader");
        reader.wait().expect("reap the reader");
        let records = parse_records(&std::fs::read(&path).unwrap_or_default());
        if let Some(last) = records.last() {
            visible_end = last.end();
        }
        stream.extend(records);
    }
    let elapsed = started.elapsed();

    let (expected, gaps, numbers) = audit(&stream, KILLS);
    eprintln!(
        "chaos: {KILLS} kills, {gaps} gaps, {expected} bytes ({:.1} MiB/s), {numbers} sequence lines in {elapsed:?}",
        expected as f64 / 1048576.0 / elapsed.as_secs_f64()
    );
    assert!(
        numbers > 1000,
        "the burst produced too little to judge: {numbers} lines"
    );
}

/// The GUI-visible stream: every published byte delivered once, in order, or covered by an explicit
/// gap (at most `max_gaps`), and the generator's sequence lines strictly increasing across gaps and
/// contiguous within a segment. Returns (bytes accounted, gaps, sequence lines seen).
fn audit(stream: &[Record], max_gaps: usize) -> (u64, usize, u64) {
    let mut expected = 0u64;
    let mut gaps = 0usize;
    let mut segments: Vec<Vec<u8>> = vec![Vec::new()];
    for record in stream {
        match record {
            Record::Data { offset, bytes } => {
                assert_eq!(
                    *offset, expected,
                    "bytes delivered twice or skipped silently at {offset}"
                );
                expected += bytes.len() as u64;
                segments.last_mut().unwrap().extend_from_slice(bytes);
            }
            Record::Gap { requested, resumed } => {
                assert_eq!(
                    *requested, expected,
                    "a gap must start where the delivered stream ended"
                );
                assert!(*resumed > *requested);
                expected = *resumed;
                gaps += 1;
                segments.push(Vec::new());
            }
        }
    }
    assert!(
        gaps <= max_gaps,
        "{gaps} gaps for {max_gaps} reader changes"
    );
    let mut last_number: Option<u64> = None;
    let mut numbers = 0u64;
    for (index, segment) in segments.iter().enumerate() {
        let text = String::from_utf8_lossy(segment);
        let mut lines: Vec<&str> = text.split('\n').collect();
        // The tail line of a segment is incomplete, and so is the head line of one that follows a gap.
        lines.pop();
        let mut previous_in_segment: Option<u64> = None;
        for (line_index, line) in lines.iter().enumerate() {
            if index > 0 && line_index == 0 {
                continue;
            }
            let Some(number) = line
                .trim_end_matches('\r')
                .strip_prefix("N:")
                .and_then(|n| n.parse::<u64>().ok())
            else {
                continue;
            };
            match (previous_in_segment, last_number) {
                (Some(previous), _) => assert_eq!(
                    number,
                    previous + 1,
                    "segment {index}: sequence broken without a gap"
                ),
                (None, Some(last)) => {
                    assert!(number > last, "{number} repeated after {last} across a gap")
                }
                (None, None) => {}
            }
            previous_in_segment = Some(number);
            last_number = Some(number);
            numbers += 1;
        }
    }
    (expected, gaps, numbers)
}

/// Handovers per run.
const HANDOVERS: usize = 20;

/// The handover run: the same burst, but each reader generation is ended the way a handover ends a
/// predecessor (handover v5 for keeper-owned sessions) instead of being killed: at a random point it
/// is told to stop, stops its reader, gives up the writer role and sends `RELEASE_PTY`, and the next
/// generation `ACQUIRE_PTY`s and recovers from the offset the GUI had reached. The stream the GUI saw
/// across all of them must be contiguous and duplicate-free, with at most one explicit gap per
/// handover.
#[test]
fn a_forced_handover_mid_burst_loses_and_duplicates_nothing() {
    let mut keeper = Keeper::start();
    let exe = std::env::current_exe().expect("test binary");
    let argv = vec![
        exe.to_string_lossy().into_owned(),
        "chaos_role_entry".into(),
        "--exact".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
    ];
    keeper.spawn("burst", argv.clone(), json!({ ROLE_ENV: "generator" }));
    let socket = keeper.socket();
    let records_dir = tempfile::tempdir().expect("records dir");

    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        | 1;
    let mut stream: Vec<Record> = Vec::new();
    let mut visible_end = 0u64;
    let mut released_with_gap = 0usize;
    let started = Instant::now();
    for generation in 0..=HANDOVERS {
        let path = records_dir.path().join(format!("gen-{generation}"));
        let mut reader = Command::new(&exe)
            .args(&argv[1..])
            .env(ROLE_ENV, "reader")
            .env("FXKP_HANDOVER", "1")
            .env("FXKP_SOCKET", &socket)
            .env("FXKP_FROM", visible_end.to_string())
            .env("FXKP_RECORDS", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start a reader generation");
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        // The handover point is the behaviour under test, so the delay is the input, not a wait.
        std::thread::sleep(Duration::from_millis(30 + seed % 120));
        // Closing its stdin is the handover request; the generation answers by releasing and exiting.
        drop(reader.stdin.take());
        let output = reader.wait_with_output().expect("reap the reader");
        assert!(
            output.status.success(),
            "generation {generation} did not hand over cleanly: {:?}",
            output.status
        );
        if String::from_utf8_lossy(&output.stdout).contains("RELEASED gap=true") {
            released_with_gap += 1;
        }
        let records = parse_records(&std::fs::read(&path).unwrap_or_default());
        if let Some(last) = records.last() {
            visible_end = last.end();
        }
        stream.extend(records);
    }
    let elapsed = started.elapsed();
    let (expected, gaps, numbers) = audit(&stream, HANDOVERS);
    eprintln!(
        "handover: {HANDOVERS} handovers, {gaps} gaps ({released_with_gap} releases wrote a gap), {expected} bytes ({:.1} MiB/s), {numbers} sequence lines in {elapsed:?}",
        expected as f64 / 1048576.0 / elapsed.as_secs_f64()
    );
    assert!(
        numbers > 1000,
        "the burst produced too little to judge: {numbers} lines"
    );
}

#[derive(Debug)]
enum Record {
    Data { offset: u64, bytes: Vec<u8> },
    Gap { requested: u64, resumed: u64 },
}

impl Record {
    fn end(&self) -> u64 {
        match self {
            Self::Data { offset, bytes } => offset + bytes.len() as u64,
            Self::Gap { resumed, .. } => *resumed,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Data { offset, bytes } => {
                out.push(0);
                out.extend(offset.to_le_bytes());
                out.extend((bytes.len() as u32).to_le_bytes());
                out.extend(bytes);
            }
            Self::Gap { requested, resumed } => {
                out.push(1);
                out.extend(requested.to_le_bytes());
                out.extend(resumed.to_le_bytes());
            }
        }
        out
    }
}

/// Whole records only: a reader killed mid-`write` leaves a torn tail that was never "delivered".
fn parse_records(bytes: &[u8]) -> Vec<Record> {
    let mut records = Vec::new();
    let mut at = 0usize;
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    while at < bytes.len() {
        match bytes[at] {
            0 if at + 13 <= bytes.len() => {
                let len = u32::from_le_bytes(bytes[at + 9..at + 13].try_into().unwrap()) as usize;
                if at + 13 + len > bytes.len() {
                    break;
                }
                records.push(Record::Data {
                    offset: word(at + 1),
                    bytes: bytes[at + 13..at + 13 + len].to_vec(),
                });
                at += 13 + len;
            }
            1 if at + 17 <= bytes.len() => {
                records.push(Record::Gap {
                    requested: word(at + 1),
                    resumed: word(at + 9),
                });
                at += 17;
            }
            _ => break,
        }
    }
    records
}

/// Entry point of the re-executed roles; a no-op in a normal test run.
#[test]
fn chaos_role_entry() {
    match std::env::var(ROLE_ENV).as_deref() {
        Ok("generator") => run_generator(),
        Ok("reader") => run_reader(),
        _ => {}
    }
}

fn run_generator() -> ! {
    let mut out = std::io::stdout().lock();
    // Output post-processing off: with `ONLCR` the kernel turns every 15-byte line into two driver
    // writes (`\n` becomes `\r\n`), and that, not the handoff, is what bounds a line-dense burst.
    // SAFETY: fd 1 is this process's PTY slave; the termios struct is filled by `tcgetattr`.
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(1, &mut termios) == 0 {
            termios.c_oflag &= !libc::OPOST;
            libc::tcsetattr(1, libc::TCSANOW, &termios);
        }
    }
    // `N:<12 digits>\n`, counted up in place: `format!` per line is what capped an unoptimized test
    // build well below the burst rate, so the generator must not be the bottleneck it measures.
    let mut line = *b"N:000000000000\n";
    let started = Instant::now();
    let mut sent = 0u64;
    let mut batch = Vec::with_capacity(64 * 1024);
    loop {
        batch.clear();
        while batch.len() < 64 * 1024 - 32 {
            for digit in line[2..14].iter_mut().rev() {
                if *digit == b'9' {
                    *digit = b'0';
                } else {
                    *digit += 1;
                    break;
                }
            }
            batch.extend_from_slice(&line);
        }
        if out.write_all(&batch).is_err() {
            std::process::exit(0);
        }
        sent += batch.len() as u64;
        let due = Duration::from_secs_f64(sent as f64 / BURST_BYTES_PER_SEC as f64);
        if let Some(ahead) = due.checked_sub(started.elapsed()) {
            // Pacing is the behaviour here: the burst rate is the acceptance figure.
            std::thread::sleep(ahead);
        }
    }
}

fn run_reader() -> ! {
    let socket = PathBuf::from(std::env::var("FXKP_SOCKET").unwrap());
    let mut from: u64 = std::env::var("FXKP_FROM").unwrap().parse().unwrap();
    let mut out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::var("FXKP_RECORDS").unwrap())
        .unwrap();
    let mut emit = |record: Record| out.write_all(&record.encode()).unwrap();
    let (mut client, mut pty) = acquire_with_retry(&socket, "burst");
    // A handover generation stops when its stdin closes (the parent's handover request).
    let stop = std::env::var("FXKP_HANDOVER").is_ok().then_some(0);
    // Recovery: what the previous generation published but never delivered.
    while from < pty.head() {
        match pty.log().read(from, 256 * 1024) {
            Ok(page) => {
                let len = page.data.len() as u64;
                emit(Record::Data {
                    offset: from,
                    bytes: page.data,
                });
                from += len;
            }
            Err(gap) => {
                emit(Record::Gap {
                    requested: from,
                    resumed: gap.resumed_at_offset,
                });
                from = gap.resumed_at_offset;
            }
        }
    }
    loop {
        match pty
            .read_once(stop.as_slice(), Some(Duration::from_millis(500)))
            .unwrap()
        {
            DirectRead::Data { offset, bytes } => {
                assert_eq!(
                    offset, from,
                    "the direct reader continues the recovered stream"
                );
                from += bytes.len() as u64;
                emit(Record::Data { offset, bytes });
            }
            DirectRead::Idle => {}
            DirectRead::Stopped => {
                // The predecessor's half of a handover: reader stopped, writer role given up, then
                // RELEASE_PTY. Everything it published was already emitted above.
                pty.stop_writing();
                let gap = client.release("burst").expect("RELEASE_PTY");
                println!("RELEASED gap={gap}");
                std::process::exit(0);
            }
            other => panic!("reader ended: {other:?}"),
        }
    }
}
