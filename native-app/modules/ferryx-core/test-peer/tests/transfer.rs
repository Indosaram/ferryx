//! The phone's tunnel against the test peer on this machine's loopback: Noise IK, a wrong pin and
//! 10 MB each way. Run it with the settings of the profile the phone library is built with:
//!
//!   cargo test --release --config profile.release.opt-level='"s"' --config profile.release.lto='"fat"' \
//!     --config profile.release.codegen-units=1 --manifest-path <this crate>/Cargo.toml -- --nocapture

use std::process::Stdio;
use std::time::{Duration, Instant};

use ferryx_attach_core::{generate_attach_identity, parse_attach_identity};
use ferryx_mobile_ffi::attach_bridge::StreamParams;
use ferryx_mobile_ffi::tunnel::Tunnel;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const PEER: &str = env!("CARGO_BIN_EXE_ferryx-core-test-peer");
const WAIT: Duration = Duration::from_secs(60);

fn params(address: &str, key: &str) -> StreamParams {
    StreamParams {
        machine_id: "test-peer".into(),
        session_id: "direct".into(),
        enrollment_epoch: "1".into(),
        pinned_machine_attach_public_key: key.into(),
        relay_origin: None,
        direct_ws_url: Some(format!("ws://{address}")),
    }
}

#[tokio::test]
async fn ten_megabytes_go_both_ways_and_a_wrong_pin_is_refused() {
    let directory = std::env::temp_dir().join(format!("ferryx-transfer-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("directory");
    let identity = directory.join("machine.json");
    let keygen = Command::new(PEER)
        .arg("keygen")
        .arg(&identity)
        .output()
        .await
        .expect("keygen");
    assert!(keygen.status.success());
    let key = parse_attach_identity(&std::fs::read(&identity).expect("identity"))
        .expect("identity")
        .public_key;
    let mut peer = Command::new(PEER)
        .arg("serve")
        .arg(&identity)
        .args(["127.0.0.1:0", "127.0.0.1:0", "127.0.0.1", "true"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("peer");
    let mut lines = BufReader::new(peer.stdout.take().expect("piped")).lines();
    let ready = loop {
        let line = tokio::time::timeout(WAIT, lines.next_line())
            .await
            .expect("in time")
            .expect("output")
            .expect("the peer runs");
        if line.contains("READY") {
            break line;
        }
    };
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    let address = |name: &str| {
        ready
            .split_whitespace()
            .find_map(|word| word.strip_prefix(name))
            .expect("address")
            .to_string()
    };

    let wrong = generate_attach_identity().public_key;
    let refused = Tunnel::open(
        &directory.join("wrong"),
        &params(&address("impostor="), &wrong),
        WAIT,
    )
    .await;
    assert!(
        refused.is_err(),
        "a machine without the pinned key was accepted"
    );
    println!("refused: {:?}", refused.err());

    let tunnel = Tunnel::open(&directory, &params(&address("direct="), &key), WAIT)
        .await
        .expect("open");
    let payload: Vec<u8> = (0..10 * 1024 * 1024u32)
        .map(|index| (index % 251) as u8)
        .collect();
    let started = Instant::now();
    let send = async {
        tunnel.write_all(b"ECHO\n".to_vec()).await.expect("write");
        for chunk in payload.chunks(256 * 1024) {
            tunnel.write_all(chunk.to_vec()).await.expect("write");
        }
    };
    let receive = async {
        let mut echoed = Vec::with_capacity(payload.len());
        while echoed.len() < payload.len() {
            echoed.extend(tunnel.read_next().await.expect("read").expect("open"));
        }
        echoed
    };
    let (_, echoed) = tokio::time::timeout(WAIT, async { tokio::join!(send, receive) })
        .await
        .expect("in time");
    assert!(echoed == payload, "the echo differs");
    println!("10 MB there and back in {:?}", started.elapsed());
    tunnel.shut_down().await;
    std::fs::remove_dir_all(&directory).ok();
}
