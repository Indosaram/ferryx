//! The Linux virtual microphone: a PipeWire `Audio/Source` node named
//! `ferryx_mic` ("Ferryx Microphone") that exists exactly as long as its sink.
//!
//! The node runs on its own PipeWire main-loop thread. `write_10ms` only pushes
//! into a lock-free ring; the process callback drains it and covers a shortfall
//! with a faded gap, so a late mixer never stalls the graph.

use std::{
    cell::Cell,
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use ferryx_rd_proto::MicSinkState;
use pipewire::{self as pw, properties::properties, spa};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::virtual_mic::{
    samples_duration, SinkFeed, UnderrunLog, VirtualMicSink, MIC_BLOCK_SAMPLES, MIC_SAMPLE_RATE,
};

pub const NODE_NAME: &str = "ferryx_mic";
pub const NODE_DESCRIPTION: &str = "Ferryx Microphone";
/// Room for PipeWire's largest default cycle (8192) plus what builds up around
/// it. Capacity only: every cycle trims the backlog to what it needs.
const RING_SAMPLES: usize = 8192 + MIC_BLOCK_SAMPLES * 2;
/// How long `open` waits for PipeWire to export the node.
const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
const SAMPLE_BYTES: usize = size_of::<f32>();

pub struct PipeWireMicSink {
    producer: Option<Producer<f32>>,
    state: Arc<AtomicU8>,
    worker: Option<Worker>,
    underruns: UnderrunLog,
}

struct Worker {
    quit: pw::channel::Sender<()>,
    thread: JoinHandle<()>,
}

impl Worker {
    fn stop(self) {
        // A failed send means the loop thread already ended on its own.
        let _ = self.quit.send(());
        if self.thread.join().is_err() {
            tracing::warn!("virtual microphone thread panicked");
        }
    }
}

impl PipeWireMicSink {
    /// Creates the `ferryx_mic` node and waits until PipeWire has exported it.
    /// PipeWire being unreachable yields `Unsupported`; a node that errors or
    /// is not exported within [`OPEN_TIMEOUT`] yields `Failed`.
    pub fn open() -> Self {
        Self::open_with_node_name(NODE_NAME)
    }

    /// [`open`](Self::open) under another `node.name`, so tests can run beside
    /// each other and beside a live host without sharing one node.
    pub fn open_with_node_name(node_name: &str) -> Self {
        let node_name = node_name.to_owned();
        let (producer, consumer) = RingBuffer::new(RING_SAMPLES);
        let feed = SinkFeed::default();
        let underruns = feed.underruns();
        let state = Arc::new(AtomicU8::new(MicSinkState::Failed as u8));
        let (quit, quit_rx) = pw::channel::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread_state = state.clone();
        let spawned = thread::Builder::new()
            .name("ferryx-mic-pw".into())
            .spawn(move || {
                if let Err(error) = run_node(
                    &node_name,
                    (consumer, feed),
                    &thread_state,
                    quit_rx,
                    &ready_tx,
                ) {
                    tracing::warn!(%error, "PipeWire unreachable for the virtual microphone");
                    thread_state.store(MicSinkState::Unsupported as u8, Ordering::Release);
                    let _ = ready_tx.try_send(MicSinkState::Unsupported);
                }
            });
        let thread = match spawned {
            Ok(thread) => thread,
            Err(error) => {
                tracing::warn!(%error, "virtual microphone thread failed to start");
                return Self::failed(MicSinkState::Failed);
            }
        };
        let worker = Worker { quit, thread };
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(MicSinkState::Ready) => Self {
                producer: Some(producer),
                state,
                worker: Some(worker),
                underruns: UnderrunLog::new(underruns),
            },
            Ok(reported) => {
                worker.stop();
                Self::failed(reported)
            }
            Err(_) => {
                tracing::warn!("virtual microphone node was not exported in time");
                worker.stop();
                Self::failed(MicSinkState::Failed)
            }
        }
    }

    fn failed(state: MicSinkState) -> Self {
        Self {
            producer: None,
            state: Arc::new(AtomicU8::new(state as u8)),
            worker: None,
            underruns: UnderrunLog::default(),
        }
    }
}

impl VirtualMicSink for PipeWireMicSink {
    fn write_10ms(&mut self, pcm: &[f32; MIC_BLOCK_SAMPLES]) {
        let Some(producer) = self.producer.as_mut() else {
            return;
        };
        tracing::info!(
            "mictrace wr t={} queued={}",
            trace_us(),
            RING_SAMPLES - producer.slots()
        );
        // This is the only producer, so the free space can only grow while we push.
        if producer.slots() < MIC_BLOCK_SAMPLES {
            return;
        }
        for &sample in pcm {
            let _ = producer.push(sample);
        }
        self.underruns.tick();
    }

    fn state(&self) -> MicSinkState {
        MicSinkState::try_from(self.state.load(Ordering::Acquire)).unwrap_or(MicSinkState::Failed)
    }

    fn queued(&self) -> Duration {
        self.producer.as_ref().map_or(Duration::ZERO, |producer| {
            samples_duration(RING_SAMPLES - producer.slots())
        })
    }
}

impl Drop for PipeWireMicSink {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop();
        }
        self.underruns.report();
    }
}

/// Whether PipeWire accepts a connection. Creates no node.
pub fn probe() -> MicSinkState {
    match connect_once() {
        Ok(()) => MicSinkState::Ready,
        Err(_) => MicSinkState::Unsupported,
    }
}

fn connect_once() -> Result<(), pw::Error> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    context.connect_rc(None)?;
    Ok(())
}

/// Runs the node until `quit` fires or PipeWire fails. Returns `Err` only
/// when PipeWire cannot be reached at all.
fn run_node(
    node_name: &str,
    source: (Consumer<f32>, SinkFeed),
    state: &Arc<AtomicU8>,
    quit: pw::channel::Receiver<()>,
    ready: &mpsc::SyncSender<MicSinkState>,
) -> Result<(), pw::Error> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;

    let set_state = {
        let state = state.clone();
        let ready = ready.clone();
        move |value: MicSinkState| {
            state.store(value as u8, Ordering::Release);
            let _ = ready.try_send(value);
        }
    };

    let core_mainloop = mainloop.clone();
    let core_state = set_state.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _seq, res, message| {
            if id == pw::core::PW_ID_CORE {
                tracing::warn!(res, message, "PipeWire connection failed");
                core_state(MicSinkState::Failed);
                core_mainloop.quit();
            }
        })
        .register();

    let stream = pw::stream::StreamBox::new(
        &core,
        node_name,
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CLASS => "Audio/Source",
            *pw::keys::NODE_NAME => node_name,
            *pw::keys::NODE_DESCRIPTION => NODE_DESCRIPTION,
            *pw::keys::NODE_LATENCY => format!("{MIC_BLOCK_SAMPLES}/{MIC_SAMPLE_RATE}"),
            *pw::keys::NODE_VIRTUAL => "true",
            *pw::keys::AUDIO_RATE => MIC_SAMPLE_RATE.to_string(),
            *pw::keys::AUDIO_CHANNELS => "1",
            "audio.position" => "MONO",
        },
    )?;

    let exported = Cell::new(false);
    let stream_mainloop = mainloop.clone();
    let stream_state = set_state;
    let _stream_listener = stream
        .add_local_listener_with_user_data(source)
        .state_changed(move |_, _, _, new| match new {
            pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming => {
                exported.set(true);
                stream_state(MicSinkState::Ready);
            }
            pw::stream::StreamState::Error(message) => {
                tracing::warn!(%message, "virtual microphone stream failed");
                stream_state(MicSinkState::Failed);
                stream_mainloop.quit();
            }
            pw::stream::StreamState::Unconnected if exported.get() => {
                stream_state(MicSinkState::Failed);
                stream_mainloop.quit();
            }
            pw::stream::StreamState::Unconnected | pw::stream::StreamState::Connecting => {}
        })
        .process(fill_buffer)
        .register()?;

    let format = format_pod();
    let mut params = [spa::pod::Pod::from_bytes(&format).ok_or(pw::Error::CreationFailed)?];
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    let quit_mainloop = mainloop.clone();
    let _quit = quit.attach(mainloop.loop_(), move |()| quit_mainloop.quit());
    mainloop.run();
    if let Err(error) = stream.disconnect() {
        tracing::debug!(%error, "virtual microphone disconnect failed");
    }
    Ok(())
}

/// Temporary measurement clock.
fn trace_us() -> u128 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros()
}

/// Fills one graph cycle from the ring.
fn fill_buffer(stream: &pw::stream::Stream, (consumer, feed): &mut (Consumer<f32>, SinkFeed)) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let requested = usize::try_from(buffer.requested()).unwrap_or(usize::MAX);
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    let frames = match data.data() {
        Some(bytes) => {
            let capacity = bytes.len() / SAMPLE_BYTES;
            let frames = match requested {
                0 => capacity.min(MIC_BLOCK_SAMPLES),
                requested => capacity.min(requested),
            };
            tracing::info!(
                "mictrace cb t={} requested={requested} capacity={capacity} queued={}",
                trace_us(),
                consumer.slots()
            );
            let mut out = bytes[..frames * SAMPLE_BYTES].chunks_exact_mut(SAMPLE_BYTES);
            feed.fill(consumer, frames, |sample| {
                if let Some(out) = out.next() {
                    out.copy_from_slice(&sample.to_le_bytes());
                }
            });
            frames
        }
        None => 0,
    };
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = SAMPLE_BYTES as _;
    *chunk.size_mut() = (frames * SAMPLE_BYTES) as _;
}

fn format_pod() -> Vec<u8> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(MIC_SAMPLE_RATE);
    info.set_channels(1);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    info.set_position(position);
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )
    .expect("a fixed audio format always serializes")
    .0
    .into_inner()
}
