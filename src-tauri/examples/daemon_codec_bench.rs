use ferryx_lib::daemon::{
    decode_binary_stream_frame, encode_daemon_stream_message, DaemonStreamMessage, DaemonStreamRead,
};
use serde_json::{from_str, to_string};
use std::borrow::Cow;
use std::hint::black_box;
use std::time::{Duration, Instant};

const PAYLOAD_SIZES: [usize; 5] = [4 * 1024, 32 * 1024, 64 * 1024, 128 * 1024, 512 * 1024];
const TARGET_BYTES_PER_MEASUREMENT: usize = 128 * 1024 * 1024;
const SESSION_ID: &str = "throughput-bench-session";

#[derive(Clone, Copy)]
struct Measurement {
    elapsed: Duration,
    mib_per_second: f64,
}

fn synthetic_terminal_bytes(size: usize) -> Vec<u8> {
    // Deterministic xorshift64* output mapped to printable ASCII. This avoids measuring a
    // trivially repetitive payload while keeping the benchmark dependency-free.
    let mut state = 0x4d59_5df4_d0f3_3173_u64;
    let mut bytes = Vec::with_capacity(size);
    for _ in 0..size {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let random = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        bytes.push(0x20 + (random % 95) as u8);
    }
    bytes
}

fn binary_encode(message: &DaemonStreamMessage<'_>) -> Vec<u8> {
    let mut frame = Vec::new();
    encode_daemon_stream_message(message, true, &mut frame).expect("encode binary frame");
    frame
}

/// Decodes like the client's stream reader: the frame lands in a read buffer (the one copy a
/// socket read makes) and the payload is split off it without another.
fn binary_decode(frame: &[u8]) -> DaemonStreamMessage<'static> {
    let mut frames = bytes::BytesMut::from(frame);
    match decode_binary_stream_frame(&mut frames, SESSION_ID) {
        Some(DaemonStreamRead::Message(message)) if frames.is_empty() => message,
        _ => panic!("binary frame did not decode"),
    }
}

fn measurement(total_payload_bytes: usize, elapsed: Duration) -> Measurement {
    let mib = total_payload_bytes as f64 / (1024.0 * 1024.0);
    Measurement {
        elapsed,
        mib_per_second: mib / elapsed.as_secs_f64(),
    }
}

fn timed(iterations: usize, size: usize, mut step: impl FnMut()) -> Measurement {
    let start = Instant::now();
    for _ in 0..iterations {
        step();
    }
    measurement(iterations * size, start.elapsed())
}

fn benchmark_size(size: usize) -> [Measurement; 4] {
    let payload = synthetic_terminal_bytes(size);
    let iterations = (TARGET_BYTES_PER_MEASUREMENT / size).max(1);
    let warmup_iterations = ((1024 * 1024) / size).clamp(4, 256);
    let message = DaemonStreamMessage::Output {
        session_id: Cow::Borrowed(SESSION_ID),
        sequence: 42,
        data: bytes::Bytes::from(payload.clone()),
        metrics_read_unix_micros: None,
    };

    // The JSON side is the production NDJSON + base64 path a client without `binaryStreamV1`
    // keeps; the binary side is the frame codec the daemon and client use once it is negotiated.
    for _ in 0..warmup_iterations {
        let mut frame = to_string(black_box(&message)).expect("encode warmup frame");
        frame.push('\n');
        let decoded: DaemonStreamMessage<'static> =
            from_str(black_box(frame.trim())).expect("decode warmup frame");
        black_box(decoded);
        black_box(binary_decode(&binary_encode(black_box(&message))));
    }

    let mut json_frame = to_string(&message).expect("encode reference frame");
    json_frame.push('\n');
    let binary_frame = binary_encode(&message);
    for decoded in [
        from_str(json_frame.trim()).expect("decode reference frame"),
        binary_decode(&binary_frame),
    ] {
        match decoded {
            DaemonStreamMessage::Output {
                data, sequence: 42, ..
            } => assert_eq!(data.as_ref(), payload.as_slice()),
            other => panic!("unexpected decoded frame: {other:?}"),
        }
    }

    let json_encode = timed(iterations, size, || {
        let mut frame = to_string(black_box(&message)).expect("encode daemon frame");
        frame.push('\n');
        black_box(frame);
    });
    let json_decode = timed(iterations, size, || {
        let decoded: DaemonStreamMessage<'static> =
            from_str(black_box(json_frame.trim())).expect("decode daemon frame");
        black_box(decoded);
    });
    let binary_encode_m = timed(iterations, size, || {
        black_box(binary_encode(black_box(&message)));
    });
    let binary_decode_m = timed(iterations, size, || {
        black_box(binary_decode(black_box(&binary_frame)));
    });
    [json_encode, json_decode, binary_encode_m, binary_decode_m]
}

fn size_label(size: usize) -> String {
    if size >= 1024 * 1024 {
        format!("{} MiB", size / (1024 * 1024))
    } else {
        format!("{} KiB", size / 1024)
    }
}

fn main() {
    println!("Daemon terminal-output codec benchmark (JSON+base64 vs binaryStreamV1 frames)");
    println!(
        "Each measurement processes ~{} MiB after warmup.",
        TARGET_BYTES_PER_MEASUREMENT / (1024 * 1024)
    );
    println!(
        "{:<9} {:>13} {:>13} {:>13} {:>13} {:>16}",
        "payload", "json enc", "json dec", "binary enc", "binary dec", "enc+dec speedup"
    );
    println!(
        "{:<9} {:>13} {:>13} {:>13} {:>13} {:>16}",
        "", "MiB/s", "MiB/s", "MiB/s", "MiB/s", "binary/json"
    );

    for size in PAYLOAD_SIZES {
        let [json_encode, json_decode, binary_encode, binary_decode] = benchmark_size(size);
        let json_total = json_encode.elapsed + json_decode.elapsed;
        let binary_total = binary_encode.elapsed + binary_decode.elapsed;
        println!(
            "{:<9} {:>13.1} {:>13.1} {:>13.1} {:>13.1} {:>15.1}x",
            size_label(size),
            json_encode.mib_per_second,
            json_decode.mib_per_second,
            binary_encode.mib_per_second,
            binary_decode.mib_per_second,
            json_total.as_secs_f64() / binary_total.as_secs_f64(),
        );
    }
}
