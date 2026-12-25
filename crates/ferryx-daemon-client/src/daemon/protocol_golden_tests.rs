//! Protocol v6 wire bytes: every fixture line must decode and re-encode to itself.

use super::*;

fn roundtrip(
    name: &str,
    fixtures: &str,
    recode: impl Fn(&str) -> serde_json::Result<String>,
    failures: &mut Vec<String>,
) {
    for line in fixtures.lines() {
        match recode(line) {
            Ok(out) if out == line => {}
            Ok(out) => failures.push(format!("{name} MISMATCH\nin  {line}\nout {out}")),
            Err(error) => failures.push(format!("{name} ERROR {error}\nin  {line}")),
        }
    }
}

fn request(line: &str) -> serde_json::Result<String> {
    serde_json::to_string(&serde_json::from_str::<DaemonRequest>(line)?)
}

fn response(line: &str) -> serde_json::Result<String> {
    serde_json::to_string(&serde_json::from_str::<DaemonResponse>(line)?)
}

#[test]
fn protocol_v6_wire_bytes_are_unchanged() {
    let mut failures = Vec::new();
    roundtrip(
        "request",
        include_str!("protocol_golden/requests.jsonl"),
        request,
        &mut failures,
    );
    roundtrip(
        "response",
        include_str!("protocol_golden/responses.jsonl"),
        response,
        &mut failures,
    );
    roundtrip(
        "stream",
        include_str!("protocol_golden/stream.jsonl"),
        |line| {
            let frame = encode_daemon_stream_frame(&decode_daemon_stream_frame(line)?)?;
            Ok(frame
                .strip_suffix('\n')
                .unwrap_or("unterminated frame")
                .to_owned())
        },
        &mut failures,
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[cfg(feature = "local-split-qa")]
#[test]
fn protocol_v6_qa_wire_bytes_are_unchanged() {
    let mut failures = Vec::new();
    roundtrip(
        "request",
        include_str!("protocol_golden/qa_requests.jsonl"),
        request,
        &mut failures,
    );
    roundtrip(
        "response",
        include_str!("protocol_golden/qa_responses.jsonl"),
        response,
        &mut failures,
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
