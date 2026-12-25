#![cfg(target_os = "linux")]

//! Real-PipeWire contract of the Linux virtual microphone. Needs a reachable
//! PipeWire session (`tests/support/with-pipewire.sh` provides one); without
//! it the test fails rather than skips.

use std::{
    env,
    io::Read,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use ferryx_rd_host::{
    virtual_mic::{open_virtual_mic, probe_virtual_mic, VirtualMicSink, MIC_BLOCK_SAMPLES},
    virtual_mic_linux::{PipeWireMicSink, NODE_NAME},
};
use ferryx_rd_proto::MicSinkState;
use pipewire as pw;

const RATE: usize = 48_000;
const TONE_HZ: f64 = 1_000.0;
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);
const RECORD_TIMEOUT: Duration = Duration::from_secs(10);
const TOOL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
enum GraphEvent {
    Added {
        id: u32,
        name: String,
        class: String,
    },
    Removed(u32),
}

/// Follows the PipeWire registry on its own loop thread, so the test waits on
/// real add/remove events instead of polling.
struct GraphWatcher {
    events: mpsc::Receiver<GraphEvent>,
    quit: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl GraphWatcher {
    fn start() -> Self {
        let (events_tx, events) = mpsc::channel();
        let (quit, quit_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            pw::init();
            let mainloop = pw::main_loop::MainLoopRc::new(None).expect("PipeWire main loop");
            let context = pw::context::ContextRc::new(&mainloop, None).expect("PipeWire context");
            let core = context
                .connect_rc(None)
                .expect("PipeWire must be reachable for this test");
            let registry = core.get_registry_rc().expect("PipeWire registry");
            let added = events_tx.clone();
            let _listener = registry
                .add_listener_local()
                .global(move |global| {
                    if global.type_ != pw::types::ObjectType::Node {
                        return;
                    }
                    let Some(props) = global.props else { return };
                    let _ = added.send(GraphEvent::Added {
                        id: global.id,
                        name: props.get("node.name").unwrap_or_default().to_owned(),
                        class: props.get("media.class").unwrap_or_default().to_owned(),
                    });
                })
                .global_remove(move |id| {
                    let _ = events_tx.send(GraphEvent::Removed(id));
                })
                .register();
            let quit_loop = mainloop.clone();
            let _quit = quit_rx.attach(mainloop.loop_(), move |()| quit_loop.quit());
            ready_tx.send(()).unwrap();
            mainloop.run();
        });
        ready_rx
            .recv_timeout(EVENT_TIMEOUT)
            .expect("registry watcher did not start");
        Self {
            events,
            quit,
            thread: Some(thread),
        }
    }

    fn wait_added(&self, name: &str) -> (u32, String) {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(GraphEvent::Added {
                    id,
                    name: added,
                    class,
                }) if added == name => return (id, class),
                Ok(_) => {}
                Err(error) => panic!("node {name} never appeared: {error}"),
            }
        }
    }

    fn wait_removed(&self, node: u32) {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(GraphEvent::Removed(id)) if id == node => return,
                Ok(_) => {}
                Err(error) => panic!("node {node} was never removed: {error}"),
            }
        }
    }
}

impl Drop for GraphWatcher {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Feeds a continuous 1 kHz tone at the mixer's real 10 ms cadence until
/// `finish` hands the sink back.
struct ToneWriter {
    stop: mpsc::Sender<()>,
    thread: JoinHandle<Box<dyn VirtualMicSink>>,
}

impl ToneWriter {
    fn start(mut sink: Box<dyn VirtualMicSink>) -> Self {
        let (stop, stop_rx) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let mut phase = 0usize;
            let mut next = Instant::now();
            loop {
                let mut block = [0.0f32; MIC_BLOCK_SAMPLES];
                for sample in &mut block {
                    let t = phase as f64 / RATE as f64;
                    *sample = (0.5 * (std::f64::consts::TAU * TONE_HZ * t).sin()) as f32;
                    phase += 1;
                }
                sink.write_10ms(&block);
                next += Duration::from_millis(10);
                match stop_rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    _ => return sink,
                }
            }
        });
        Self { stop, thread }
    }

    fn finish(self) -> Box<dyn VirtualMicSink> {
        drop(self.stop);
        self.thread.join().expect("tone writer panicked")
    }
}

/// Runs a tool with stdout captured and a hard deadline; a hung tool is
/// killed and fails the test.
fn run_bounded(program: &str, args: &[&str]) -> String {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap_or_else(|error| panic!("{program} failed to start: {error}"));
    let mut stdout = child.stdout.take().unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        let _ = done_tx.send(text);
    });
    match done_rx.recv_timeout(TOOL_TIMEOUT) {
        Ok(text) => {
            let status = child.wait().unwrap();
            assert!(status.success(), "{program} exited with {status}");
            text
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{program} hung for {TOOL_TIMEOUT:?} and was killed");
        }
    }
}

/// `pw-record` reading `ferryx_mic` as raw 48 kHz mono f32 on stdout.
struct Recorder {
    child: Child,
    chunks: mpsc::Receiver<Vec<u8>>,
    /// Holds the `.raw` link pw-record writes to.
    _out: tempfile::TempDir,
}

impl Recorder {
    fn start(node_name: &str) -> Self {
        // pw-record picks the container from the file name, and PipeWire 1.0 (ubuntu-24.04)
        // has no `--raw`: a `.raw` link to stdout gets bare samples from every version.
        let out = tempfile::tempdir().expect("recording directory");
        let link = out.path().join("take.raw");
        std::os::unix::fs::symlink("/dev/stdout", &link).expect("link stdout");
        let mut child = Command::new("pw-record")
            .args([
                "--target",
                node_name,
                "--rate",
                "48000",
                "--channels",
                "1",
                "--format",
                "f32",
            ])
            .arg(&link)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("pw-record failed to start");
        let mut stdout = child.stdout.take().unwrap();
        let (chunk_tx, chunks) = mpsc::channel();
        thread::spawn(move || {
            let mut buffer = vec![0u8; 16 * 1024];
            while let Ok(read @ 1..) = stdout.read(&mut buffer) {
                if chunk_tx.send(buffer[..read].to_vec()).is_err() {
                    return;
                }
            }
        });
        Self {
            child,
            chunks,
            _out: out,
        }
    }

    /// Collects `samples` samples, or fewer if the stream ends; never waits
    /// past `deadline`.
    fn collect(&mut self, samples: usize, deadline: Instant) -> Vec<f32> {
        let mut bytes = Vec::with_capacity(samples * 4);
        while bytes.len() < samples * 4 {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.chunks.recv_timeout(left) {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                Err(_) => break,
            }
        }
        bytes
            .chunks_exact(4)
            .take(samples)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Share of the power at `hz` (Goertzel, in [0, 1]) and the RMS level.
fn tone_share(samples: &[f32], hz: f64) -> (f64, f64) {
    let n = samples.len() as f64;
    let coefficient = 2.0 * (std::f64::consts::TAU * hz / RATE as f64).cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &sample in samples {
        let s0 = f64::from(sample) + coefficient * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let tone_power = (s1 * s1 + s2 * s2 - coefficient * s1 * s2) * 2.0 / (n * n);
    let total_power = samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / n;
    let share = if total_power > 0.0 {
        tone_power / total_power
    } else {
        0.0
    };
    (share, total_power.sqrt())
}

fn assert_tone(samples: &[f32], label: &str) {
    assert_eq!(
        samples.len(),
        RATE,
        "{label}: pw-record delivered a short take"
    );
    // The first cycles can be silence while the link settles; judge the rest.
    let steady = &samples[RATE / 4..];
    let (share, rms) = tone_share(steady, TONE_HZ);
    let (off_share, _) = tone_share(steady, 1_500.0);
    println!("{label}: 1 kHz share {share:.3}, 1.5 kHz share {off_share:.4}, rms {rms:.3}");
    assert!(rms > 0.05, "{label}: recording is silent (rms {rms})");
    assert!(
        share > 0.5,
        "{label}: 1 kHz carries only {share:.3} of the power"
    );
    assert!(
        off_share < 0.05,
        "{label}: energy off the tone ({off_share:.3})"
    );
}

fn pw_dump_excerpt(node: u32) -> serde_json::Value {
    let dump: serde_json::Value =
        serde_json::from_str(&run_bounded("pw-dump", &[])).expect("pw-dump printed JSON");
    dump.as_array()
        .expect("pw-dump prints an array")
        .iter()
        .find(|object| object["id"] == node)
        .cloned()
        .unwrap_or_else(|| panic!("pw-dump has no object {node}"))
}

/// A node name no other test, test process or live host shares.
fn unique_node_name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{NODE_NAME}_test_{}_{n}", std::process::id())
}

fn open_ready(watcher: &GraphWatcher, node_name: &str) -> (Box<dyn VirtualMicSink>, u32) {
    let sink: Box<dyn VirtualMicSink> = Box::new(PipeWireMicSink::open_with_node_name(node_name));
    assert_eq!(sink.state(), MicSinkState::Ready);
    let (node, class) = watcher.wait_added(node_name);
    assert_eq!(class, "Audio/Source");
    (sink, node)
}

#[test]
fn pipewire_virtual_mic_lifecycle() {
    // Given: a reachable PipeWire session and a registry watcher.
    assert_eq!(
        probe_virtual_mic(),
        MicSinkState::Ready,
        "PipeWire is unreachable on this Linux host"
    );
    let watcher = GraphWatcher::start();
    let node_name = unique_node_name();

    // When: the sink opens. Then: pw-dump shows its node as an Audio/Source.
    let (sink, node) = open_ready(&watcher, &node_name);
    let object = pw_dump_excerpt(node);
    let props = &object["info"]["props"];
    println!(
        "pw-dump excerpt: {}",
        serde_json::to_string_pretty(&serde_json::json!({
            "id": object["id"],
            "type": object["type"],
            "info": {
                "state": object["info"]["state"],
                "props": {
                    "node.name": props["node.name"],
                    "node.description": props["node.description"],
                    "media.class": props["media.class"],
                    "node.latency": props["node.latency"],
                    "node.virtual": props["node.virtual"],
                    "audio.rate": props["audio.rate"],
                    "audio.channels": props["audio.channels"],
                    "audio.position": props["audio.position"],
                },
            },
        }))
        .unwrap()
    );
    assert_eq!(props["node.name"], node_name.as_str());
    assert_eq!(props["media.class"], "Audio/Source");
    assert_eq!(props["node.description"], "Ferryx Microphone");

    // When: a 1 kHz tone is written. Then: pw-record hears 1 kHz for 1 s.
    let writer = ToneWriter::start(sink);
    let mut recorder = Recorder::start(&node_name);
    let take = recorder.collect(RATE, Instant::now() + RECORD_TIMEOUT);
    drop(recorder);
    assert_tone(&take, "first open");
    let sink = writer.finish();

    // When: the sink drops. Then: the node leaves the graph.
    drop(sink);
    watcher.wait_removed(node);

    // When: the sink drops mid-stream with a recorder attached. Then: the node
    // goes away and the recorder is bounded by its deadline, never hung.
    let (sink, node) = open_ready(&watcher, &node_name);
    let writer = ToneWriter::start(sink);
    let mut recorder = Recorder::start(&node_name);
    let head = recorder.collect(RATE / 10, Instant::now() + RECORD_TIMEOUT);
    assert_eq!(head.len(), RATE / 10, "recorder never started streaming");
    drop(writer.finish());
    watcher.wait_removed(node);
    let tail_deadline = Instant::now() + Duration::from_secs(2);
    let _ = recorder.collect(RATE * 10, tail_deadline);
    assert!(Instant::now() < tail_deadline + Duration::from_millis(500));
    drop(recorder);

    // When: the sink reopens after that. Then: it works like the first time.
    let (sink, node) = open_ready(&watcher, &node_name);
    let writer = ToneWriter::start(sink);
    let mut recorder = Recorder::start(&node_name);
    let take = recorder.collect(RATE, Instant::now() + RECORD_TIMEOUT);
    drop(recorder);
    assert_tone(&take, "reopened");
    drop(writer.finish());
    watcher.wait_removed(node);
}

#[test]
fn pipewire_virtual_mic_reports_no_wait_while_nothing_records() {
    let watcher = GraphWatcher::start();
    let (mut sink, _) = open_ready(&watcher, &unique_node_name());
    for _ in 0..100 {
        sink.write_10ms(&[0.25; MIC_BLOCK_SAMPLES]);
    }
    let queued = sink.queued();
    assert!(queued <= Duration::from_millis(20), "queued {queued:?}");
}

#[test]
fn unreachable_pipewire_reports_unsupported_without_panicking() {
    const CHILD: &str = "FERRYX_VIRTUAL_MIC_UNREACHABLE_CHILD";
    if env::var_os(CHILD).is_some() {
        assert_eq!(probe_virtual_mic(), MicSinkState::Unsupported);
        let mut sink = open_virtual_mic();
        assert!(matches!(
            sink.state(),
            MicSinkState::Unsupported | MicSinkState::Failed
        ));
        sink.write_10ms(&[0.25; MIC_BLOCK_SAMPLES]);
        drop(sink);
        return;
    }

    // Given: a runtime dir with no PipeWire socket, in a child process so the
    // environment change is process-local.
    let runtime = tempfile::tempdir().unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "unreachable_pipewire_reports_unsupported_without_panicking",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PIPEWIRE_RUNTIME_DIR", runtime.path())
        .env("PIPEWIRE_REMOTE", "ferryx-test-no-such-pipewire")
        .status()
        .unwrap();
    assert!(status.success(), "child reported {status}");
}
