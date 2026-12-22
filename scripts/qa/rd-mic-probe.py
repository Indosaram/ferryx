# Temporary instrumentation, applied on the runner only. One STAGE line per pipeline event, all
# stamped with Instant's CLOCK_MONOTONIC reading, which every process on the machine shares.
# An "onset" is the first sample above 0.02 after 200 ms below it: one per chirp.
ONSET = """
#[allow(dead_code)]
fn probe_onset(quiet: &std::sync::atomic::AtomicUsize, samples: impl Iterator<Item = f32>) -> Option<usize> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut run = quiet.load(Relaxed);
    let mut hit = None;
    for (i, x) in samples.enumerate() {
        if x.abs() > 0.02 {
            if run >= 9600 {
                hit = Some(i);
            }
            run = 0;
        } else {
            run = run.saturating_add(1);
        }
    }
    quiet.store(run, Relaxed);
    hit
}
"""

def patch(path, pairs, helper=False):
    s = open(path).read()
    for old, new in pairs:
        assert s.count(old) == 1, (path, old)
        s = s.replace(old, new)
    if helper:
        s += ONSET
    open(path, "w").write(s)

R = "crates/ferryx-rd/"

# Viewer: the device callback (assumed 48 kHz; the rate is printed to check).
patch(R + "ferryx-rd-render/src/audio.rs", [(
    "            let timestamp = info.timestamp();\n            if let Some(latency) = timestamp.callback.duration_since(&timestamp.capture) {\n                writer.note_capture_latency(latency);\n            }\n",
    "            let probe_at = std::time::Instant::now();\n            let timestamp = info.timestamp();\n            if let Some(latency) = timestamp.callback.duration_since(&timestamp.capture) {\n                writer.note_capture_latency(latency);\n            }\n"
    "            static QUIET: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);\n"
    "            let step = usize::from(probe_channels);\n"
    "            if let Some(i) = probe_onset(&QUIET, input.iter().step_by(step).map(|s| <f32 as FromSample<T>>::from_sample_(*s))) {\n"
    "                eprintln!(\"STAGE cap at={probe_at:?} behind={} rate={probe_rate} latency_us={}\", input.len() / step - i, timestamp.callback.duration_since(&timestamp.capture).map_or(0, |d| d.as_micros()));\n"
    "            }\n",
), (
    "    let mut scratch = vec![0.0f32; usize::from(config.channels) * CALLBACK_SCRATCH_FRAMES];\n    device.build_input_stream(",
    "    let mut scratch = vec![0.0f32; usize::from(config.channels) * CALLBACK_SCRATCH_FRAMES];\n    let probe_channels = config.channels;\n    let probe_rate = format!(\"{:?}\", config.sample_rate);\n    device.build_input_stream(",
)], helper=True)

# Viewer: the 10 ms frame, voice processing and Opus.
patch("src-tauri/src/ipc/remote_desktop_mic.rs", [(
    "        self.meter(pcm);\n",
    "        let probe_in = Instant::now();\n        static RAW: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);\n        static CLEAN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);\n"
    "        if let Some(i) = probe_onset(&RAW, pcm.iter().copied()) {\n            eprintln!(\"STAGE framed at={probe_in:?} idx={i}\");\n        }\n        self.meter(pcm);\n",
), (
    "        let frame = MicFrame {\n            frame_seq: tick.frame_seq,",
    "        if let Some(i) = probe_onset(&CLEAN, frame.iter().copied()) {\n            eprintln!(\"STAGE enc in={probe_in:?} out={:?} seq={} idx={i}\", Instant::now(), tick.frame_seq);\n        }\n        let frame = MicFrame {\n            frame_seq: tick.frame_seq,",
)], helper=True)

# Host: arrival, mixer tick, ring push.
patch(R + "ferryx-rd-host/src/mic_hub.rs", [(
    "        inbox.push_back(Arrival { frame, arrival_us });\n",
    "        eprintln!(\"STAGE rx at={arrival:?} seq={}\", frame.frame_seq);\n        inbox.push_back(Arrival { frame, arrival_us });\n",
), (
    "            sink.write_10ms(&mix);\n",
    "            static MIX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);\n            let probe_idx = probe_onset(&MIX, mix.iter().copied());\n            sink.write_10ms(&mix);\n"
    "            for (_, stats) in &played {\n                eprintln!(\"STAGE tick at={:?} seq={:?} buffered={} target={} kind={:?} queued_us={} idx={probe_idx:?}\", Instant::now(), stats.last_pull_seq, stats.buffered_ms, stats.target_ms, stats.last_pull, queued.as_micros());\n            }\n",
)], helper=True)

# Host: the PipeWire process callback (main-loop thread, not the realtime one).
patch(R + "ferryx-rd-host/src/virtual_mic_linux.rs", [(
    "            feed.fill(consumer, frames, |sample| {\n                if let Some(out) = out.next() {\n                    out.copy_from_slice(&sample.to_le_bytes());\n                }\n            });\n",
    "            let probe_at = std::time::Instant::now();\n            let before = consumer.slots();\n            let mut probe_out = Vec::with_capacity(frames);\n            feed.fill(consumer, frames, |sample| {\n                probe_out.push(sample);\n                if let Some(out) = out.next() {\n                    out.copy_from_slice(&sample.to_le_bytes());\n                }\n            });\n"
    "            static OUT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);\n            let idx = probe_onset(&OUT, probe_out.iter().copied());\n            eprintln!(\"STAGE drain at={probe_at:?} before={before} requested={frames} after={} idx={idx:?}\", consumer.slots());\n",
)], helper=True)
