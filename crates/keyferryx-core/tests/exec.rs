//! End-to-end exec tests over a real agent socket and a real compiled child.
//!
//! Unix-only: the harness binds `agent.sock` and drives it with `UnixStream`.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use keyferryx_core::identity::{DeviceId, MemoryStore};
use keyferryx_core::lease::{revoke_lease, sync_epoch_anchor, ArgSlot};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{Broker, BrokerConfig, BrokerError, Envelope, Reply};
use keyferryx_core::store::{ItemId, ItemKind};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::time::timeout;
use uuid::Uuid;

const STEP: Duration = Duration::from_secs(10);
const SECRET: &str = "KFX-CANARY-7f3a9";
const TITLE: &str = "gh token";

const FIXTURE_SOURCE: &str = r#"
fn encode(secret: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = secret.as_bytes();
    let mut out = String::new();
    let mut index = 0;
    while index < bytes.len() {
        let remaining = bytes.len() - index;
        let b0 = bytes[index];
        let b1 = if remaining > 1 { bytes[index + 1] } else { 0 };
        let b2 = if remaining > 2 { bytes[index + 2] } else { 0 };
        let value = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(char::from(TABLE[((value >> 18) & 63) as usize]));
        out.push(char::from(TABLE[((value >> 12) & 63) as usize]));
        out.push(if remaining > 1 {
            char::from(TABLE[((value >> 6) & 63) as usize])
        } else {
            '='
        });
        out.push(if remaining > 2 {
            char::from(TABLE[(value & 63) as usize])
        } else {
            '='
        });
        index += 3;
    }
    out
}
fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "len".to_owned());
    let secret = std::env::var("KEYFERRYX_SECRET").unwrap_or_default();
    match mode.as_str() {
        "len" => println!("{}", secret.len()),
        "raw" => println!("{secret}"),
        "b64" => println!("{}", encode(&secret)),
        "env" => {
            let mut names: Vec<String> = std::env::vars().map(|(key, _)| key).collect();
            names.sort_unstable();
            println!("{}", names.join(","));
        }
        "exit7" => std::process::exit(7),
        _ => std::process::exit(2),
    }
}
"#;

fn accepting() -> Arc<ScriptedPresence> {
    Arc::new(ScriptedPresence::new(
        std::iter::repeat_with(|| Ok(PresenceMethod::Scripted)).take(128),
    ))
}

struct Harness {
    home: PathBuf,
    broker: Arc<Broker>,
    item: ItemId,
    last_lease_id: std::sync::Mutex<Option<Uuid>>,
    tasks: Option<tokio::task::JoinSet<()>>,
}

impl Harness {
    async fn new() -> Self {
        let home = std::env::temp_dir().join(format!("kfx-exec-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&home).expect("create home");
        let store = Arc::new(MemoryStore::default());
        let config = BrokerConfig::new(home.clone(), DeviceId::new(), store)
            .approval_timeout(Duration::from_secs(3))
            .presence_timeout(Duration::from_millis(500))
            .machine_id("test-machine".to_owned());
        let broker = Broker::start(config, accepting()).expect("broker start");
        let item = ItemId::try_from(Uuid::new_v4().to_string()).expect("item id");
        broker
            .owner_item_add(&ItemInput {
                id: Some(item.clone()),
                kind: ItemKind::ApiKey,
                title: TITLE.to_owned(),
                username: None,
                secret: SECRET.to_owned(),
                origin: None,
                tags: Vec::new(),
            })
            .expect("add item");
        let endpoints = keyferryx_core::service::default_endpoints(&home).expect("endpoints");
        let tasks = keyferryx_core::service::start_all(Arc::clone(&broker), endpoints)
            .await
            .expect("listeners");
        Self {
            home,
            broker,
            item,
            last_lease_id: std::sync::Mutex::new(None),
            tasks: Some(tasks),
        }
    }

    fn socket(&self) -> PathBuf {
        self.home.join("agent.sock")
    }

    async fn stop(&mut self) {
        let tasks = self.tasks.take().expect("listener tasks");
        self.broker.shutdown().await.expect("shutdown");
        timeout(STEP, keyferryx_core::service::stop_all(tasks))
            .await
            .expect("stop listeners");
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn request(id: &str, method: &str, params: Value) -> String {
    serde_json::to_string(&Envelope {
        id: id.to_owned(),
        method: method.to_owned(),
        params,
    })
    .expect("serialize request")
}

async fn roundtrip(path: &Path, lines: &[String]) -> Vec<Reply> {
    let stream = timeout(STEP, async {
        loop {
            match tokio::net::UnixStream::connect(path).await {
                Ok(stream) => return stream,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("connect socket: {error}"),
            }
        }
    })
    .await
    .expect("connect within bound");
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    for line in lines {
        timeout(STEP, writer.write_all(line.as_bytes()))
            .await
            .expect("write within bound")
            .expect("write request");
        timeout(STEP, writer.write_all(b"\n"))
            .await
            .expect("newline within bound")
            .expect("write newline");
        timeout(STEP, writer.flush())
            .await
            .expect("flush within bound")
            .expect("flush request");
    }
    let mut replies = Vec::new();
    for _ in lines {
        let mut line = String::new();
        timeout(STEP, reader.read_line(&mut line))
            .await
            .expect("reply within bound")
            .expect("read reply");
        replies.push(serde_json::from_str(&line).expect("parse reply"));
    }
    replies
}

fn error_code(reply: &Reply) -> &str {
    reply
        .error
        .as_ref()
        .expect("expected error reply")
        .code
        .as_str()
}

fn result(reply: &Reply) -> &Value {
    reply.result.as_ref().expect("expected result reply")
}

fn harness_fixture_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kfx-exec-fixture-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    dir
}

fn fixture_program() -> PathBuf {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY
        .get_or_init(|| {
            let dir = harness_fixture_dir();
            let source = dir.join("print_env_len.rs");
            let binary = dir.join("print_env_len");
            std::fs::write(&source, FIXTURE_SOURCE).expect("write fixture source");
            let mut rustc = std::process::Command::new("rustc");
            rustc
                .arg("--edition=2021")
                .arg("-O")
                .arg("-o")
                .arg(&binary)
                .arg(&source);
            let output = rustc.output().expect("compile exec fixture");
            assert!(
                output.status.success(),
                "rustc failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            binary
        })
        .clone()
}

fn mode_slot() -> Vec<ArgSlot> {
    vec![ArgSlot::Param {
        name: "mode".to_owned(),
        pattern: "len|raw|b64|env|exit7".to_owned(),
    }]
}

fn copied_fixture() -> PathBuf {
    let dir = harness_fixture_dir();
    let path = dir.join("print_env_len");
    std::fs::copy(fixture_program(), &path).expect("copy fixture");
    path
}

async fn exec_lease_with_approval(
    harness: &Harness,
    program: &Path,
    slots: Vec<ArgSlot>,
    interpreter: bool,
    signed_approval: bool,
) -> Result<String, String> {
    let broker = Arc::clone(&harness.broker);
    let approver = tokio::spawn(async move {
        for _ in 0..200 {
            if let Some(approval) = broker
                .owner_approvals_list()
                .expect("list approvals")
                .first()
            {
                return broker
                    .owner_decide(approval.id, true, None, interpreter && signed_approval)
                    .await;
            }
            tokio::task::yield_now().await;
        }
        panic!("approval never became pending");
    });
    let replies = roundtrip(
        &harness.socket(),
        &[request(
            "lease",
            "request_lease",
            json!({
                "item": harness.item.to_string(),
                "reason": "exec test",
                "purpose": {
                    "kind": "exec",
                    "program_path": program.to_string_lossy(),
                    "interpreter": interpreter,
                    "argv_template": slots,
                    "env_name": "KEYFERRYX_SECRET",
                },
            }),
        )],
    )
    .await;
    let decision = approver.await.expect("approver task");
    if let Some(error) = &replies[0].error {
        if let Err(BrokerError::InterpreterRefused) = decision {
            return Err(error.code.clone());
        }
        return Err(format!("unexpected error: {} / {:?}", error.code, decision));
    }
    decision.expect("owner decision");
    let lease_id: Uuid =
        serde_json::from_value(result(&replies[0])["lease_id"].clone()).expect("lease id");
    *harness.last_lease_id.lock().expect("lease id mutex") = Some(lease_id);
    Ok(result(&replies[0])["token"]
        .as_str()
        .expect("lease token")
        .to_owned())
}

async fn exec_lease(
    harness: &Harness,
    program: &Path,
    slots: Vec<ArgSlot>,
    interpreter: bool,
) -> String {
    exec_lease_with_approval(harness, program, slots, interpreter, true)
        .await
        .expect("lease issued")
}

async fn exec_lease_with_ttl(
    harness: &Harness,
    program: &Path,
    slots: Vec<ArgSlot>,
    ttl: i64,
) -> String {
    let broker = Arc::clone(&harness.broker);
    let approver = tokio::spawn(async move {
        for _ in 0..200 {
            if let Some(approval) = broker
                .owner_approvals_list()
                .expect("list approvals")
                .first()
            {
                return broker
                    .owner_decide(approval.id, true, Some(ttl), false)
                    .await;
            }
            tokio::task::yield_now().await;
        }
        panic!("approval never became pending");
    });
    let replies = roundtrip(
        &harness.socket(),
        &[request(
            "lease",
            "request_lease",
            json!({
                "item": harness.item.to_string(),
                "reason": "exec test",
                "purpose": {
                    "kind": "exec",
                    "program_path": program.to_string_lossy(),
                    "interpreter": false,
                    "argv_template": slots,
                    "env_name": "KEYFERRYX_SECRET",
                },
            }),
        )],
    )
    .await;
    approver
        .await
        .expect("approver task")
        .expect("owner decision");
    assert!(replies[0].error.is_none(), "{:?}", replies[0].error);
    let lease_id: Uuid =
        serde_json::from_value(result(&replies[0])["lease_id"].clone()).expect("lease id");
    *harness.last_lease_id.lock().expect("lease id mutex") = Some(lease_id);
    result(&replies[0])["token"]
        .as_str()
        .expect("lease token")
        .to_owned()
}

async fn exec_call(harness: &Harness, token: &str, argv: Value, cwd: Option<&Path>) -> Reply {
    let mut params = json!({ "lease_token": token, "params": argv });
    if let Some(cwd) = cwd {
        params["cwd"] = json!(cwd.to_string_lossy());
    }
    roundtrip(&harness.socket(), &[request("exec", "exec", params)])
        .await
        .remove(0)
}

#[tokio::test]
async fn naming_a_different_program_than_the_lease_pins_is_refused_before_spawn() {
    // Given: a lease pinned to the fixture binary.
    let mut harness = Harness::new().await;
    let program = fixture_program();
    let token = exec_lease(&harness, &program, mode_slot(), false).await;
    // When: the caller names a shell instead of the pinned program.
    let params = json!({ "lease_token": token, "params": { "mode": "len" }, "program": "/bin/sh" });
    let reply = roundtrip(&harness.socket(), &[request("exec", "exec", params)])
        .await
        .remove(0);
    // Then: refused with a named code, and the single-use lease is still unspent.
    assert_eq!(error_code(&reply), "PROGRAM_MISMATCH");
    let params = json!({
        "lease_token": token,
        "params": { "mode": "len" },
        "program": program.to_string_lossy(),
    });
    let ran = roundtrip(&harness.socket(), &[request("exec2", "exec", params)])
        .await
        .remove(0);
    assert!(
        ran.error.is_none(),
        "naming the pinned program runs it: {:?}",
        ran.error
    );
    assert_eq!(result(&ran)["exit_code"], json!(0));
    harness.stop().await;
}

#[tokio::test]
async fn interpreter_programs_are_refused_without_approval() {
    let mut harness = Harness::new().await;
    for program in ["/usr/bin/env", "/bin/sh"] {
        let result =
            exec_lease_with_approval(&harness, Path::new(program), Vec::new(), true, false).await;
        assert_eq!(result, Err("INTERPRETER_REFUSED".to_owned()), "{program}");
        assert!(
            harness.last_lease_id.lock().expect("lease mutex").is_none(),
            "no lease id may be recorded for {program}"
        );
    }
    harness.stop().await;
}

#[tokio::test]
async fn revoked_leases_are_refused_before_filesystem_checks() {
    let mut harness = Harness::new().await;
    let program = copied_fixture();
    let token = exec_lease(&harness, &program, mode_slot(), false).await;
    let lease_id = *harness
        .last_lease_id
        .lock()
        .expect("lease id mutex")
        .as_ref()
        .expect("recorded lease id");
    let mut store = harness.broker.store_for_test().expect("store");
    let mut leases = harness
        .broker
        .lease_state_for_test(&store)
        .expect("lease state");
    revoke_lease(&mut leases, lease_id).expect("revoke lease");
    let epoch = leases.state_epoch();
    drop(leases);
    sync_epoch_anchor(&mut store, epoch).expect("sync epoch anchor");
    drop(store);
    std::fs::remove_file(&program).expect("delete pinned binary");
    let reply = exec_call(&harness, &token, json!({ "mode": "len" }), None).await;
    let message = reply
        .error
        .as_ref()
        .expect("revoked exec must fail")
        .message
        .as_str();
    assert!(
        message.contains("revoked"),
        "expected lease revocation, got {message}"
    );
    harness.stop().await;
}

#[tokio::test]
async fn expired_leases_are_refused_before_filesystem_checks() {
    let mut harness = Harness::new().await;
    let program = copied_fixture();
    let token = exec_lease_with_ttl(&harness, &program, mode_slot(), 1).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    std::fs::remove_file(&program).expect("delete pinned binary");
    let reply = exec_call(&harness, &token, json!({ "mode": "len" }), None).await;
    let message = reply
        .error
        .as_ref()
        .expect("expired exec must fail")
        .message
        .as_str();
    assert!(
        message.contains("expired"),
        "expected lease expiration, got {message}"
    );
    harness.stop().await;
}

#[tokio::test]
async fn shell_argv_cannot_turn_a_pinned_program_into_a_command() {
    let mut harness = Harness::new().await;
    let program = fixture_program();
    let slots = vec![ArgSlot::Param {
        name: "arg".to_owned(),
        pattern: "[a-z]+".to_owned(),
    }];
    let token = exec_lease(&harness, &program, slots, false).await;
    let reply = exec_call(&harness, &token, json!({ "arg": "x;rm" }), None).await;
    assert_eq!(error_code(&reply), "INVALID_ARGS");
    harness.stop().await;
}

#[tokio::test]
async fn pinned_fixture_reports_secret_length_and_redacts_echoes() {
    let mut harness = Harness::new().await;
    let program = fixture_program();
    let len_token = exec_lease(&harness, &program, mode_slot(), false).await;
    let len_reply = exec_call(&harness, &len_token, json!({ "mode": "len" }), None).await;
    assert!(len_reply.error.is_none(), "{:?}", len_reply.error);
    assert_eq!(result(&len_reply)["exit_code"], json!(0));
    assert_eq!(
        result(&len_reply)["stdout"]
            .as_str()
            .expect("stdout")
            .trim(),
        SECRET.len().to_string()
    );

    let raw_token = exec_lease(&harness, &program, mode_slot(), false).await;
    let b64_token = exec_lease(&harness, &program, mode_slot(), false).await;
    let raw = exec_call(&harness, &raw_token, json!({ "mode": "raw" }), None).await;
    let b64 = exec_call(&harness, &b64_token, json!({ "mode": "b64" }), None).await;
    for reply in [&raw, &b64] {
        let text = serde_json::to_string(reply).expect("serialize reply");
        assert!(!text.contains(SECRET));
    }
    harness.stop().await;
}

#[tokio::test]
async fn mutating_the_pinned_binary_refuses_execution() {
    let mut harness = Harness::new().await;
    let program = copied_fixture();
    let token = exec_lease(&harness, &program, mode_slot(), false).await;
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&program)
        .expect("open fixture");
    file.write_all(b"x").expect("mutate fixture");
    drop(file);
    let reply = exec_call(&harness, &token, json!({}), None).await;
    assert_eq!(error_code(&reply), "PROGRAM_CHANGED");
    harness.stop().await;
}

#[tokio::test]
async fn invalid_argv_parameter_refuses_execution() {
    let mut harness = Harness::new().await;
    let program = fixture_program();
    let slots = vec![ArgSlot::Param {
        name: "mode".to_owned(),
        pattern: "[a-z]+".to_owned(),
    }];
    let token = exec_lease(&harness, &program, slots, false).await;
    let reply = exec_call(&harness, &token, json!({ "mode": "--x;rm" }), None).await;
    assert_eq!(error_code(&reply), "INVALID_ARGS");
    harness.stop().await;
}

#[tokio::test]
async fn child_environment_contains_only_base_vars_and_the_lease_var() {
    let mut harness = Harness::new().await;
    let program = fixture_program();
    let token = exec_lease(&harness, &program, mode_slot(), false).await;
    std::env::set_var("KFX_PARENT_LEAK", "should-not-appear");
    let reply = exec_call(&harness, &token, json!({ "mode": "env" }), None).await;
    let stdout = result(&reply)["stdout"]
        .as_str()
        .expect("stdout")
        .to_owned();
    assert!(!stdout.contains("KFX_PARENT_LEAK"));
    assert!(stdout.contains("KEYFERRYX_SECRET"));
    harness.stop().await;
}
