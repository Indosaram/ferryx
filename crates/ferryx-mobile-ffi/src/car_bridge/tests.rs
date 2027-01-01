//! Unit and end-to-end tests for the common Rust Car Bridge (`car_bridge`).

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ferryx_attach_core::generate_attach_identity;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::attach_bridge;

use super::client::{
    cap_spoken_reply, resolve_utterance_option, CarBridgeStatus, CarClient, CarDecision,
    CarRecentMessage, CarTurnRequest, CarTurnResponse,
};
use super::credentials::{
    migrate_legacy_direct_file, CachedDeviceToken, CarAccountMachine, CarCredentials, CarStore,
};
use super::live_session::{self, CarLiveStartRequest, CarLiveStartResponse};
use super::{
    wire_answer_decision_json, wire_decisions_json, wire_live_start_json,
    wire_recent_messages_json, wire_status_json, wire_turn_json, CarError, CarErrorCode,
};

fn json_response(status: StatusCode, value: serde_json::Value) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec(&value).expect("serialize mock json");
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
        .expect("build mock response")
}

/// Shared mock host gateway state that serves both Direct TCP and Account Noise IK pipes.
struct MockHostState {
    expected_token: Mutex<String>,
    threads: Mutex<Vec<serde_json::Value>>,
    turns: Mutex<Vec<serde_json::Value>>,
    decisions: Mutex<Vec<serde_json::Value>>,
    answered: Mutex<Vec<(String, serde_json::Value)>>,
    seen_request_ids: Mutex<Vec<String>>,
    pair_exchange_calls: AtomicUsize,
    paired_devices: Mutex<Vec<(String, String)>>,
    unknown_once: Mutex<bool>,
    fail_thread_not_found_once: Mutex<bool>,
    standby_holder_id: Mutex<Option<String>>,
    live_received_pcm: Mutex<Vec<Vec<u8>>>,
    live_received_text: Mutex<Vec<String>>,
    live_pcm_notify: Notify,
    live_text_notify: Notify,
    next_pair_token: Mutex<String>,
}

impl MockHostState {
    fn new(token: &str) -> Arc<Self> {
        Arc::new(Self {
            expected_token: Mutex::new(token.to_owned()),
            threads: Mutex::new(Vec::new()),
            turns: Mutex::new(Vec::new()),
            decisions: Mutex::new(Vec::new()),
            answered: Mutex::new(Vec::new()),
            seen_request_ids: Mutex::new(Vec::new()),
            pair_exchange_calls: AtomicUsize::new(0),
            paired_devices: Mutex::default(),
            unknown_once: Mutex::new(false),
            fail_thread_not_found_once: Mutex::new(false),
            standby_holder_id: Mutex::new(None),
            live_received_pcm: Mutex::new(Vec::new()),
            live_received_text: Mutex::new(Vec::new()),
            live_pcm_notify: Notify::new(),
            live_text_notify: Notify::new(),
            next_pair_token: Mutex::new(token.to_owned()),
        })
    }
}

async fn handle_mock_host(
    mut req: Request<Incoming>,
    state: Arc<MockHostState>,
) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let raw_path = req.uri().path().to_owned();
    // Normalize optional `/host/<machineId>/...` prefix used in Direct relay standby tests.
    let path = if let Some(rest) = raw_path.strip_prefix("/host/") {
        match rest.find('/') {
            Some(idx) => rest[idx..].to_owned(),
            None => "/".to_owned(),
        }
    } else {
        raw_path.clone()
    };

    // Unauthenticated pair exchange inside encrypted Noise IK tunnel.
    if method == Method::POST && path == "/api/v1/pair/exchange" {
        let body = req
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        if parsed
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
        {
            return json_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "code": "INVALID_CODE" }),
            );
        }
        state.pair_exchange_calls.fetch_add(1, Ordering::SeqCst);
        let text = |name: &str| parsed[name].as_str().unwrap_or_default().to_owned();
        state
            .paired_devices
            .lock()
            .unwrap()
            .push((text("installationId"), text("deviceName")));
        let tok = state
            .next_pair_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        *state
            .expected_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = tok.clone();
        return json_response(
            StatusCode::OK,
            serde_json::json!({
                "token": tok,
                "device": { "id": "dev-1", "name": "Ferryx Car" },
                "machineId": "m-1",
                "displayName": "Studio Mac"
            }),
        );
    }

    // All other routes require Bearer device token.
    let expected = state
        .expected_token
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let auth_ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {expected}"));
    if !auth_ok {
        return json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": { "code": "UNAUTHORIZED", "message": "bad token" } }),
        );
    }

    // Live Voice WebSocket upgrade (excluding `/api/v1/voice/live/capabilities`).
    if method == Method::GET
        && path.starts_with("/api/v1/voice/live/")
        && path != "/api/v1/voice/live/capabilities"
    {
        let is_ws = req
            .headers()
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        let ws_key = req
            .headers()
            .get("sec-websocket-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if !is_ws || ws_key.is_none() {
            return json_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "code": "BAD_WS" }),
            );
        }
        let accept = derive_accept_key(ws_key.unwrap().as_bytes());
        let session_id = path.trim_start_matches("/api/v1/voice/live/").to_owned();
        let on_upgrade = hyper::upgrade::on(&mut req);
        let ws_state = Arc::clone(&state);
        tokio::spawn(async move {
            let Ok(upgraded) = on_upgrade.await else {
                return;
            };
            let mut ws =
                WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await;
            let ready = serde_json::json!({
                "type": "ready",
                "sessionId": session_id,
                "provider": "openai",
                "sampleRateInHz": 16000,
                "sampleRateOutHz": 24000,
                "pendingDecisionCount": 0
            })
            .to_string();
            let _ = ws.send(Message::Text(ready.into())).await;

            while let Some(Ok(msg)) = ws.next().await {
                match msg {
                    Message::Binary(bytes) => {
                        ws_state
                            .live_received_pcm
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(bytes.to_vec());
                        ws_state.live_pcm_notify.notify_waiters();
                        // Echo back a 24kHz-marked PCM response frame.
                        let mut reply_pcm = b"OUT24:".to_vec();
                        reply_pcm.extend_from_slice(&bytes);
                        let _ = ws.send(Message::Binary(reply_pcm.into())).await;
                    }
                    Message::Text(text) => {
                        let s = text.as_str().to_owned();
                        ws_state
                            .live_received_text
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(s.clone());
                        ws_state.live_text_notify.notify_waiters();
                        if s.contains("\"barge_in\"") {
                            let _ = ws
                                .send(Message::Text(r#"{"type":"barge_in_ack"}"#.into()))
                                .await;
                        } else if s.contains("\"stop\"") {
                            let _ = ws
                                .send(Message::Text(
                                    r#"{"type":"closed","reason":"client_stop"}"#.into(),
                                ))
                                .await;
                            let _ = ws.close(None).await;
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
        return Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .header("sec-websocket-accept", accept)
            .body(Full::new(Bytes::new()))
            .expect("build 101 response");
    }

    // Standby simulation on non-holder path (`/host/standby-1/...`).
    if let Some(holder_id) = state
        .standby_holder_id
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
    {
        if raw_path.starts_with("/host/standby-1/") {
            return json_response(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": {
                        "code": "SUPERVISOR_STANDBY",
                        "message": "standby",
                        "details": {
                            "holderMachineId": holder_id,
                            "holderLabel": "Holder Mac"
                        }
                    }
                }),
            );
        }
    }

    let body = req
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();

    match (method, path.as_str()) {
        (Method::GET, "/api/v1/supervisor/panel") => {
            let decisions = state
                .decisions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            json_response(
                StatusCode::OK,
                serde_json::json!({
                    "decisions": decisions,
                    "sessions": [
                        { "sessionRef": "s-perm", "title": "Deploy Prod" },
                        { "sessionRef": "s-appr", "title": "PR Review" },
                        { "sessionRef": "s-q", "title": "Ask Design" }
                    ]
                }),
            )
        }
        (Method::GET, "/api/v1/voice/live/capabilities") => json_response(
            StatusCode::OK,
            serde_json::json!({
                "available": true,
                "defaultProvider": "openai",
                "providers": [],
                "settings": { "provider": "auto" }
            }),
        ),
        (Method::POST, "/api/v1/voice/live/sessions") => {
            let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            assert_eq!(parsed["transport"], "pcm_ws");
            assert_eq!(parsed["includePendingDecisions"], true);
            json_response(
                StatusCode::OK,
                serde_json::json!({
                    "sessionId": "lv-sess-1",
                    "provider": "openai",
                    "transport": "pcm_ws",
                    "model": "gpt-realtime",
                    "voice": "marin",
                    "sampleRateInHz": 16000,
                    "sampleRateOutHz": 24000,
                    "threadId": "thr-car-1",
                    "pendingDecisionCount": 0
                }),
            )
        }
        (Method::POST, p)
            if p.starts_with("/api/v1/supervisor/decisions/") && p.ends_with("/answer") =>
        {
            let session_ref = p
                .trim_start_matches("/api/v1/supervisor/decisions/")
                .trim_end_matches("/answer")
                .to_owned();
            let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            state
                .answered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((session_ref, parsed));
            json_response(StatusCode::OK, serde_json::json!({ "ok": true }))
        }
        (Method::GET, "/api/v1/supervisor/chat/threads") => {
            let threads = state
                .threads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            json_response(StatusCode::OK, serde_json::json!({ "threads": threads }))
        }
        (Method::POST, "/api/v1/supervisor/chat/threads") => {
            let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let title = parsed["title"].as_str().unwrap_or("Car").to_owned();
            let mut threads = state.threads.lock().unwrap_or_else(PoisonError::into_inner);
            let thread_id = format!("thr-car-{}", threads.len() + 1);
            let entry = serde_json::json!({
                "threadId": thread_id,
                "title": title,
                "parentThreadId": serde_json::Value::Null
            });
            threads.push(entry.clone());
            json_response(StatusCode::OK, entry)
        }
        (Method::GET, p)
            if p.starts_with("/api/v1/supervisor/chat/threads/") && !p.ends_with("/turns") =>
        {
            let turns = state
                .turns
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            json_response(StatusCode::OK, serde_json::json!({ "turns": turns }))
        }
        (Method::POST, p)
            if p.starts_with("/api/v1/supervisor/chat/threads/") && p.ends_with("/turns") =>
        {
            let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let req_id = parsed["requestId"].as_str().unwrap_or("").to_owned();
            state
                .seen_request_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(req_id);

            {
                let mut missing = state
                    .fail_thread_not_found_once
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if *missing {
                    *missing = false;
                    return json_response(
                        StatusCode::NOT_FOUND,
                        serde_json::json!({ "error": { "code": "NOT_FOUND", "message": "gone" } }),
                    );
                }
            }

            {
                let mut unknown = state
                    .unknown_once
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if *unknown {
                    *unknown = false;
                    return json_response(
                        StatusCode::BAD_GATEWAY,
                        serde_json::json!({
                            "error": {
                                "code": "REFERENCE_OUTCOME_UNKNOWN",
                                "message": "lost answer"
                            }
                        }),
                    );
                }
            }

            let prompt = parsed["prompt"].as_str().unwrap_or("");
            let sys_ctx = parsed["systemContext"].as_str().unwrap_or("");
            assert!(
                sys_ctx.contains("driving"),
                "expected driving systemContext, got {sys_ctx:?}"
            );
            json_response(
                StatusCode::OK,
                serde_json::json!({
                    "status": "completed",
                    "assistantTurn": {
                        "content": format!("Reply to: {prompt}")
                    }
                }),
            )
        }
        _ => json_response(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": { "code": "NOT_FOUND" } }),
        ),
    }
}

async fn serve_http_and_ws<IO>(io: IO, state: Arc<MockHostState>)
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |req| {
        let state = Arc::clone(&state);
        async move { Ok::<_, Infallible>(handle_mock_host(req, state).await) }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades()
        .await;
}

async fn spawn_direct_mock_host(state: Arc<MockHostState>) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind direct host");
    let addr = listener.local_addr().expect("direct host addr");
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                serve_http_and_ws(tcp, state).await;
            });
        }
    });
    addr
}

/// Spawns a local mock Account + Relay server that handles `/grants`, `/api/v1/attach/session`
/// (with optional `homeRelayOrigin` redirect), and splices WebSocket attach connections directly
/// into `attach_bridge::test_machine::spawn`.
async fn spawn_mock_account_and_relay(
    expected_account_token: String,
    machine_public_key: String,
    test_machine_addr: SocketAddr,
    redirect_to_home: Option<SocketAddr>,
    grant_calls: Arc<AtomicUsize>,
    alloc_calls: Arc<AtomicUsize>,
) -> SocketAddr {
    let grants = Arc::default();
    spawn_recording_account_and_relay(
        expected_account_token,
        machine_public_key,
        test_machine_addr,
        redirect_to_home,
        grant_calls,
        alloc_calls,
        grants,
    )
    .await
}

/// Keeps what each `/grants` request asked for in `grants`.
async fn spawn_recording_account_and_relay(
    expected_account_token: String,
    machine_public_key: String,
    test_machine_addr: SocketAddr,
    redirect_to_home: Option<SocketAddr>,
    grant_calls: Arc<AtomicUsize>,
    alloc_calls: Arc<AtomicUsize>,
    grants: Arc<Mutex<Vec<serde_json::Value>>>,
) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind relay");
    let addr = listener.local_addr().expect("relay addr");
    let self_origin = format!("http://{addr}");

    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let expected_account_token = expected_account_token.clone();
            let machine_public_key = machine_public_key.clone();
            let self_origin = self_origin.clone();
            let grant_calls = Arc::clone(&grant_calls);
            let alloc_calls = Arc::clone(&alloc_calls);
            let grants = Arc::clone(&grants);
            tokio::spawn(async move {
                // Peek first 4 bytes: GET requests are WebSocket attach streams spliced straight
                // into the real Noise IK `test_machine`; POST requests are account/relay HTTP APIs.
                let mut peek = [0u8; 4];
                if tcp.peek(&mut peek).await.is_err() {
                    return;
                }
                if &peek == b"GET " {
                    if let Ok(mut upstream) = TcpStream::connect(test_machine_addr).await {
                        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut upstream).await;
                    }
                    let _ = tcp.shutdown().await;
                    return;
                }

                let service = hyper::service::service_fn(move |req: Request<Incoming>| {
                    let expected_account_token = expected_account_token.clone();
                    let machine_public_key = machine_public_key.clone();
                    let self_origin = self_origin.clone();
                    let grant_calls = Arc::clone(&grant_calls);
                    let alloc_calls = Arc::clone(&alloc_calls);
                    let grants = Arc::clone(&grants);
                    async move {
                        let auth_ok = req
                            .headers()
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v == format!("Bearer {expected_account_token}"));
                        if !auth_ok {
                            return Ok::<_, Infallible>(json_response(
                                StatusCode::UNAUTHORIZED,
                                serde_json::json!({ "code": "UNAUTHORIZED" }),
                            ));
                        }
                        let method = req.method().clone();
                        let path = req.uri().path().to_owned();
                        let body = req
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();
                        let parsed: serde_json::Value =
                            serde_json::from_slice(&body).unwrap_or_default();

                        if method == Method::POST && path.ends_with("/grants") {
                            assert_eq!(parsed["grantScope"], "machine");
                            assert!(!parsed["attachPublicKey"].as_str().unwrap_or("").is_empty());
                            grant_calls.fetch_add(1, Ordering::SeqCst);
                            grants.lock().unwrap().push(parsed);
                            return Ok(json_response(
                                StatusCode::OK,
                                serde_json::json!({
                                    "grantId": "grant-1",
                                    "machineId": "m-1",
                                    "relayOrigin": self_origin,
                                    "pairingToken": "pair-token-xyz",
                                    "machineAttachPublicKey": machine_public_key,
                                    "grantScope": "machine",
                                    "expiresAt": 9999999999i64
                                }),
                            ));
                        }
                        if method == Method::POST && path == "/api/v1/attach/session" {
                            alloc_calls.fetch_add(1, Ordering::SeqCst);
                            if let Some(home) = redirect_to_home {
                                return Ok(json_response(
                                    StatusCode::OK,
                                    serde_json::json!({
                                        "sessionId": "direct",
                                        "homeRelayOrigin": format!("http://{home}")
                                    }),
                                ));
                            }
                            return Ok(json_response(
                                StatusCode::OK,
                                serde_json::json!({
                                    "sessionId": "direct"
                                }),
                            ));
                        }
                        Ok(json_response(
                            StatusCode::NOT_FOUND,
                            serde_json::json!({ "code": "NOT_FOUND" }),
                        ))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    addr
}

#[test]
fn credentials_serde_and_host_storage_round_trip_and_legacy_migration() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = CarStore::dir(dir.path());

    let account_creds = CarCredentials::Account {
        account_origin: "https://account.ferryx.dev".into(),
        relay_origin: "https://relay.ferryx.dev".into(),
        account_session_token: "acct-secret".into(),
        installation_id: "inst-123".into(),
        device_name: None,
        holder_machine_id: Some("m-1".into()),
        bot_id: Some("work".into()),
        machines: vec![CarAccountMachine {
            machine_id: "m-1".into(),
            machine_record_id: "rec-1".into(),
            display_name: "Studio Mac".into(),
            enrollment_epoch: "4".into(),
            attach_public_key: "pub-key-b64".into(),
            relay_origin: Some("https://relay.ferryx.dev".into()),
            home_relay_origin: Some("https://home.ferryx.dev".into()),
            online: true,
        }],
    };

    let wire = serde_json::to_value(&account_creds).expect("serialize");
    assert_eq!(wire["mode"], "account");
    assert_eq!(wire["accountOrigin"], "https://account.ferryx.dev");
    assert_eq!(wire["relayOrigin"], "https://relay.ferryx.dev");
    assert_eq!(wire["accountSessionToken"], "acct-secret");
    assert_eq!(wire["installationId"], "inst-123");
    assert_eq!(wire["holderMachineId"], "m-1");
    assert_eq!(wire["botId"], "work");
    assert_eq!(wire["machines"][0]["machineRecordId"], "rec-1");
    assert_eq!(
        wire["machines"][0]["homeRelayOrigin"],
        "https://home.ferryx.dev"
    );

    store.save_credentials(&account_creds).expect("save");
    assert_eq!(store.load_credentials().expect("load"), Some(account_creds));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("credentials.json"))
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    store.clear_all().expect("clear");
    assert_eq!(store.load_credentials().expect("load after clear"), None);

    // Legacy carplay-credentials.json migration.
    let legacy_path = dir.path().join("carplay-credentials.json");
    std::fs::write(
        &legacy_path,
        r#"{"baseURL":"https://direct.example.com/","token":"dev-tok-1"}"#,
    )
    .expect("write legacy");
    let migrated = migrate_legacy_direct_file(&legacy_path, |creds| store.save_credentials(creds))
        .expect("migrate")
        .expect("migrated creds");
    assert_eq!(
        migrated,
        CarCredentials::Direct {
            base_url: "https://direct.example.com".into(),
            token: "dev-tok-1".into(),
            label: None,
        }
    );
    assert!(
        !legacy_path.exists(),
        "legacy file should be removed after migration"
    );
}

#[test]
fn utterance_grammar_and_spoken_reply_capping_are_safe_and_localized() {
    let options = vec!["Approve".to_owned(), "Deny".to_owned()];
    assert_eq!(resolve_utterance_option("approve", &options), Some(0));
    assert_eq!(resolve_utterance_option("승인해줘", &options), Some(0));
    assert_eq!(resolve_utterance_option("허용", &options), Some(0));
    assert_eq!(resolve_utterance_option("deny", &options), Some(1));
    assert_eq!(resolve_utterance_option("거부해", &options), Some(1));
    assert_eq!(resolve_utterance_option("아니요", &options), Some(1));

    // Ambiguous / conversational prompts NEVER guess.
    assert_eq!(
        resolve_utterance_option("what does this command do?", &options),
        None
    );
    assert_eq!(resolve_utterance_option("빌드 상태 알려줘", &options), None);
    assert_eq!(resolve_utterance_option("승인하지 마세요", &options), None);
    assert_eq!(resolve_utterance_option("do not allow", &options), None);

    let long_en = "First sentence is done. Second sentence explains detail. Third sentence adds more. Fourth sentence overflows the spoken cap cleanly.";
    let capped_en = cap_spoken_reply(long_en, Some("en-US"));
    assert!(capped_en.ends_with("More on your phone."), "{capped_en}");
    assert!(capped_en.chars().count() <= 220, "{capped_en}");

    let long_ko = "첫 번째 문장입니다. 두 번째 문장에서 빌드 결과를 설명합니다. 세 번째 문장에서 테스트 통과 여부를 알려드립니다. 네 번째 문장은 자동차에서 읽기에는 너무 길어서 휴대폰으로 넘깁니다.";
    let capped_ko = cap_spoken_reply(long_ko, Some("ko-KR"));
    assert!(
        capped_ko.ends_with("더 자세한 내용은 폰에서 확인하세요."),
        "{capped_ko}"
    );
    assert!(capped_ko.chars().count() <= 220, "{capped_ko}");
}

#[tokio::test]
async fn direct_mode_chat_idempotent_resend_standby_redirect_decisions_and_recent_messages() {
    let state = MockHostState::new("direct-tok-1");
    *state.unknown_once.lock().unwrap() = true;
    *state.standby_holder_id.lock().unwrap() = Some("holder-2".into());
    *state.decisions.lock().unwrap() = vec![
        serde_json::json!({
            "sessionRef": "s-q",
            "prompt": { "promptId": "p-q", "kind": "question", "question": "Which port?", "options": ["3000", "8080"] }
        }),
        serde_json::json!({
            "sessionRef": "s-perm",
            "prompt": { "promptId": "p-perm", "kind": "permission", "question": "Run deploy?", "command": "deploy.sh", "screenRevision": "rev-1", "options": ["Allow", "Deny"] }
        }),
        serde_json::json!({
            "sessionRef": "s-appr",
            "prompt": { "promptId": "p-appr", "kind": "approval", "question": "Merge PR?", "options": ["Approve", "Reject"] }
        }),
    ];
    *state.turns.lock().unwrap() = vec![
        serde_json::json!({ "turnId": "t1", "threadId": "thr-car-1", "role": "user", "content": "Hello", "createdAt": "2026-12-26T10:00:00Z" }),
        serde_json::json!({ "turnId": "t2", "threadId": "thr-car-1", "role": "assistant", "content": "Hi there", "createdAt": "2026-12-26T10:00:05Z" }),
        serde_json::json!({ "turnId": "t3", "threadId": "thr-car-1", "role": "user", "content": "Status?", "createdAt": "2026-12-26T10:01:00Z" }),
    ];

    let addr = spawn_direct_mock_host(Arc::clone(&state)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = CarStore::dir(dir.path());
    store
        .save_credentials(&CarCredentials::Direct {
            base_url: format!("http://{addr}/host/standby-1"),
            token: "direct-tok-1".into(),
            label: Some("My Mac".into()),
        })
        .expect("save direct creds");

    let client = CarClient::new(store.clone());

    // 1. Send turn hits 409 SUPERVISOR_STANDBY -> retries on `/host/holder-2`, then hits
    //    REFERENCE_OUTCOME_UNKNOWN -> resends once with the exact same requestId and completes!
    let resp = client
        .send_turn(CarTurnRequest {
            prompt: "Check build status".into(),
            request_id: Some("req-idempotent-1".into()),
            thread_id: None,
            thread_title: None,
            locale: Some("en-US".into()),
            mentions: vec!["s-perm".into()],
            resolve_pending_decision: false,
        })
        .await
        .expect("send turn");
    assert_eq!(resp.status, "completed");
    assert_eq!(resp.reply, "Reply to: Check build status");
    assert_eq!(resp.request_id, "req-idempotent-1");
    let seen = state.seen_request_ids.lock().unwrap().clone();
    assert_eq!(seen, vec!["req-idempotent-1", "req-idempotent-1"]);

    // 2. Switch direct base to holder directly to verify status, decisions sorting, answer, and recent messages.
    store
        .save_credentials(&CarCredentials::Direct {
            base_url: format!("http://{addr}/host/holder-2"),
            token: "direct-tok-1".into(),
            label: Some("Holder Mac".into()),
        })
        .expect("save holder creds");

    let status = client.status().await;
    assert!(status.signed_in);
    assert_eq!(status.mode.as_deref(), Some("direct"));
    assert_eq!(status.host_label.as_deref(), Some("Holder Mac"));
    assert!(status.live_available);
    assert_eq!(status.live_provider.as_deref(), Some("openai"));
    assert_eq!(status.pending_decision_count, 3);

    let decisions = client.list_decisions().await.expect("list decisions");
    assert_eq!(decisions.len(), 3);
    assert_eq!(decisions[0].kind, "permission");
    assert_eq!(decisions[1].kind, "approval");
    assert_eq!(decisions[2].kind, "question");

    // 3. Unambiguous Korean approval answers top-priority permission decision.
    let acted = client
        .resolve_utterance_and_act("승인해줘", Some("ko-KR"), None)
        .await
        .expect("resolve utterance");
    assert_eq!(acted.status, "decision_answered");
    let answered = state.answered.lock().unwrap().clone();
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0].0, "s-perm");
    assert_eq!(answered[0].1["promptId"], "p-perm");
    assert_eq!(answered[0].1["screenRevision"], "rev-1");
    assert_eq!(answered[0].1["optionIndex"], 0);

    // 4. Ambiguous utterance falls back to supervisor chat (never guesses a decision).
    let fallback = client
        .resolve_utterance_and_act("배포 전에 테스트 돌려줘", Some("ko-KR"), None)
        .await
        .expect("fallback chat");
    assert_eq!(fallback.status, "completed");
    assert_eq!(state.answered.lock().unwrap().len(), 1);

    // 5. Recent messages returns chronological tail capped by limit.
    let recent = client
        .list_recent_messages(Some(2), None)
        .await
        .expect("recent messages");
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].turn_id, "t2");
    assert_eq!(recent[1].turn_id, "t3");
    assert!(recent[1].timestamp_ms > recent[0].timestamp_ms);

    // 6. 404 NOT_FOUND on cached thread triggers 1x thread recreation.
    *state.fail_thread_not_found_once.lock().unwrap() = true;
    state.threads.lock().unwrap().clear();
    let recreated = client
        .send_turn(CarTurnRequest {
            prompt: "After delete".into(),
            ..Default::default()
        })
        .await
        .expect("recreated thread turn");
    assert_eq!(recreated.status, "completed");
}

#[tokio::test]
async fn account_noise_ik_e2ee_grant_cache_reuse_chat_and_live_pcm_ws_round_trip() {
    let machine_identity = generate_attach_identity();
    let host_state = MockHostState::new("e2ee-device-token-1");

    // Spawn real Noise IK responder via attach_bridge::test_machine!
    let host_for_machine = Arc::clone(&host_state);
    let test_machine_addr =
        attach_bridge::test_machine::spawn(machine_identity.clone(), "m-1", "1", move |pipe| {
            let host = Arc::clone(&host_for_machine);
            async move {
                serve_http_and_ws(pipe, host).await;
            }
        })
        .await;

    let grant_calls = Arc::new(AtomicUsize::new(0));
    let home_alloc_calls = Arc::new(AtomicUsize::new(0));
    let entry_alloc_calls = Arc::new(AtomicUsize::new(0));

    let home_relay_addr = spawn_mock_account_and_relay(
        "acct-sess-tok".into(),
        machine_identity.public_key.clone(),
        test_machine_addr,
        None,
        Arc::clone(&grant_calls),
        Arc::clone(&home_alloc_calls),
    )
    .await;

    let entry_account_addr = spawn_mock_account_and_relay(
        "acct-sess-tok".into(),
        machine_identity.public_key.clone(),
        test_machine_addr,
        Some(home_relay_addr),
        Arc::clone(&grant_calls),
        Arc::clone(&entry_alloc_calls),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let store = CarStore::dir(dir.path());
    store
        .save_credentials(&CarCredentials::Account {
            account_origin: format!("http://{entry_account_addr}"),
            relay_origin: format!("http://{entry_account_addr}"),
            account_session_token: "acct-sess-tok".into(),
            installation_id: "install-car-1".into(),
            device_name: None,
            holder_machine_id: Some("m-1".into()),
            bot_id: None,
            machines: vec![CarAccountMachine {
                machine_id: "m-1".into(),
                machine_record_id: "rec-1".into(),
                display_name: "Studio Mac".into(),
                enrollment_epoch: "1".into(),
                attach_public_key: machine_identity.public_key.clone(),
                relay_origin: Some(format!("http://{entry_account_addr}")),
                home_relay_origin: None,
                online: true,
            }],
        })
        .expect("save account creds");

    let client = CarClient::new(store.clone());

    // 1. First turn: runs /grants -> /attach/session (redirected to home_relay) -> Noise IK ->
    //    /api/v1/pair/exchange -> caches deviceToken -> creates thread -> sends turn!
    let turn1 = client
        .send_turn(CarTurnRequest {
            prompt: "Run tests on main".into(),
            ..Default::default()
        })
        .await
        .expect("first e2ee turn");
    assert_eq!(turn1.status, "completed");
    assert_eq!(turn1.reply, "Reply to: Run tests on main");
    assert_eq!(grant_calls.load(Ordering::SeqCst), 1);
    assert_eq!(host_state.pair_exchange_calls.load(Ordering::SeqCst), 1);
    assert!(home_alloc_calls.load(Ordering::SeqCst) >= 1);

    // 2. Second turn reuses cached deviceToken (ZERO extra /grants or /pair/exchange calls!).
    let turn2 = client
        .send_turn(CarTurnRequest {
            prompt: "Any failures?".into(),
            ..Default::default()
        })
        .await
        .expect("second e2ee turn");
    assert_eq!(turn2.status, "completed");
    assert_eq!(grant_calls.load(Ordering::SeqCst), 1);
    assert_eq!(host_state.pair_exchange_calls.load(Ordering::SeqCst), 1);

    // 3. Live Voice V2 over the Noise IK E2EE tunnel: binary PCM16 + JSON events round-trip!
    let received_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let received_pcm = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let ev_notify = Arc::new(Notify::new());
    let pcm_notify = Arc::new(Notify::new());

    let ev_buf = Arc::clone(&received_events);
    let ev_sig = Arc::clone(&ev_notify);
    let pcm_buf = Arc::clone(&received_pcm);
    let pcm_sig = Arc::clone(&pcm_notify);

    let started = live_session::start_live(
        store.clone(),
        CarLiveStartRequest {
            locale: Some("en-US".into()),
            ..Default::default()
        },
        move |event_json| {
            ev_buf
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(event_json.to_owned());
            ev_sig.notify_waiters();
        },
        move |pcm| {
            pcm_buf
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(pcm.to_vec());
            pcm_sig.notify_waiters();
        },
    )
    .await
    .expect("start e2ee live session");

    assert_eq!(started.session_id, "lv-sess-1");
    assert_eq!(started.sample_rate_in_hz, 16_000);
    assert_eq!(started.sample_rate_out_hz, 24_000);

    // Wait for initial `ready` JSON event from host over E2EE WS.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notified = ev_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if received_events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.contains("\"ready\""))
            {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("ready event received");

    // Push 16 kHz PCM16 chunk and verify 24 kHz PCM16 round-trip.
    let sample_pcm = vec![0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
    live_session::push_pcm(&started.session_id, &sample_pcm).expect("push pcm");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notified = pcm_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !received_pcm.lock().unwrap().is_empty() {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("echoed pcm received");

    let echoed = received_pcm.lock().unwrap()[0].clone();
    assert_eq!(&echoed[..6], b"OUT24:");
    assert_eq!(&echoed[6..], sample_pcm.as_slice());

    // Barge-in frame reaches server and returns `barge_in_ack`.
    live_session::barge_in(&started.session_id).expect("barge in");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notified = ev_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if received_events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.contains("\"barge_in_ack\""))
            {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("barge_in_ack received");

    live_session::stop_live(&started.session_id).expect("stop live");
    assert!(!live_session::is_session_active(&started.session_id));
}

#[tokio::test]
async fn account_mode_fails_closed_on_machine_key_changed() {
    let machine_a = generate_attach_identity();
    let machine_b = generate_attach_identity();
    let dir = tempfile::tempdir().expect("tempdir");
    let store = CarStore::dir(dir.path());

    // Pin machine_a at epoch "1".
    attach_bridge::record_pin(
        &store.attach_dir().unwrap(),
        "m-1",
        "1",
        &machine_a.public_key,
    )
    .expect("record initial pin");

    let grant_calls = Arc::new(AtomicUsize::new(0));
    let alloc_calls = Arc::new(AtomicUsize::new(0));
    let host_state = MockHostState::new("unused");
    let test_machine_addr =
        attach_bridge::test_machine::spawn(machine_b.clone(), "m-1", "1", move |pipe| {
            let host = Arc::clone(&host_state);
            async move { serve_http_and_ws(pipe, host).await }
        })
        .await;
    let relay_addr = spawn_mock_account_and_relay(
        "acct-tok".into(),
        machine_b.public_key.clone(),
        test_machine_addr,
        None,
        Arc::clone(&grant_calls),
        Arc::clone(&alloc_calls),
    )
    .await;

    store
        .save_credentials(&CarCredentials::Account {
            account_origin: format!("http://{relay_addr}"),
            relay_origin: format!("http://{relay_addr}"),
            account_session_token: "acct-tok".into(),
            installation_id: "inst-1".into(),
            device_name: None,
            holder_machine_id: Some("m-1".into()),
            bot_id: None,
            machines: vec![CarAccountMachine {
                machine_id: "m-1".into(),
                machine_record_id: "rec-1".into(),
                display_name: "Studio Mac".into(),
                enrollment_epoch: "1".into(),
                // Different key at the SAME enrollment epoch!
                attach_public_key: machine_b.public_key.clone(),
                relay_origin: Some(format!("http://{relay_addr}")),
                home_relay_origin: None,
                online: true,
            }],
        })
        .expect("save creds");

    let client = CarClient::new(store);
    let err = client
        .list_decisions()
        .await
        .expect_err("must fail closed on key change");
    assert_eq!(err.code, CarErrorCode::MachineKeyChanged);
    assert_eq!(
        grant_calls.load(Ordering::SeqCst),
        0,
        "must not grant before pin check"
    );
    assert_eq!(
        alloc_calls.load(Ordering::SeqCst),
        0,
        "must not dial before pin check"
    );
}

/// The upgrade makes the key of the phone's own pairing the core's key. A grant with the same key and
/// installation takes over the phone's device record and ends its token, so the car has its own.
#[tokio::test]
async fn the_car_asks_again_with_an_adopted_key_and_as_a_device_of_its_own() {
    let machine = generate_attach_identity();
    let adopted = generate_attach_identity();
    let host_state = MockHostState::new("car-token");
    *host_state.next_pair_token.lock().unwrap() = "car-token".into();
    let dir = tempfile::tempdir().expect("tempdir");
    let store = CarStore::dir(dir.path());
    let grants: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();

    let (bound, host) = (Arc::clone(&grants), Arc::clone(&host_state));
    let (phone, next) = (store.clone(), adopted.clone());
    let test_machine_addr = attach_bridge::test_machine::spawn_bound(
        machine.clone(),
        "m-1",
        "1",
        move |key| {
            let bound = bound.lock().unwrap();
            bound.iter().any(|grant| grant["attachPublicKey"] == key)
        },
        move |pipe| {
            // The upgrade happens while the first grant is being redeemed.
            attach_bridge::adopt_identity(&phone.attach_dir().unwrap(), &next, || {
                phone.save_device_tokens(&Default::default()).unwrap();
                Ok(())
            })
            .unwrap();
            serve_http_and_ws(pipe, Arc::clone(&host))
        },
    )
    .await;
    let relay_addr = spawn_recording_account_and_relay(
        "acct-tok".into(),
        machine.public_key.clone(),
        test_machine_addr,
        None,
        Arc::default(),
        Arc::default(),
        Arc::clone(&grants),
    )
    .await;
    // As the page sends them.
    let origin = format!("http://{relay_addr}");
    let credentials: CarCredentials = serde_json::from_value(serde_json::json!({
        "mode": "account",
        "accountOrigin": origin,
        "relayOrigin": origin,
        "accountSessionToken": "acct-tok",
        "installationId": "inst-1",
        "deviceName": " Android - Chrome ",
        "holderMachineId": "m-1",
        "machines": [{
            "machineId": "m-1",
            "machineRecordId": "rec-1",
            "displayName": "Studio Mac",
            "enrollmentEpoch": "1",
            "attachPublicKey": machine.public_key,
            "relayOrigin": origin,
            "online": true
        }]
    }))
    .unwrap();
    store.save_credentials(&credentials).expect("save creds");

    let client = CarClient::new(store.clone());
    for _ in 0..3 {
        client.list_decisions().await.expect("the car connects");
    }
    let grants = grants.lock().unwrap();
    assert_eq!(grants.len(), 2, "one grant for each key");
    assert_ne!(grants[0]["attachPublicKey"], adopted.public_key);
    assert_eq!(grants[1]["attachPublicKey"], adopted.public_key);
    // The computer lists it beside the phone, by the phone's name.
    let listed = ("inst-1.car".to_owned(), "Android - Chrome (car)".to_owned());
    assert!(grants
        .iter()
        .all(|grant| grant["installationId"] == listed.0 && grant["deviceLabel"] == listed.1));
    let paired = host_state.paired_devices.lock().unwrap();
    assert_eq!(*paired, [listed.clone(), listed]);
}

#[tokio::test]
async fn account_mode_evicts_stale_device_token_on_401_and_regrants_once() {
    let machine_identity = generate_attach_identity();
    let host_state = MockHostState::new("active-new-token");
    *host_state.next_pair_token.lock().unwrap() = "active-new-token".into();

    let host_for_machine = Arc::clone(&host_state);
    let test_machine_addr =
        attach_bridge::test_machine::spawn(machine_identity.clone(), "m-1", "2", move |pipe| {
            let host = Arc::clone(&host_for_machine);
            async move { serve_http_and_ws(pipe, host).await }
        })
        .await;

    let grant_calls = Arc::new(AtomicUsize::new(0));
    let alloc_calls = Arc::new(AtomicUsize::new(0));
    let relay_addr = spawn_mock_account_and_relay(
        "acct-tok".into(),
        machine_identity.public_key.clone(),
        test_machine_addr,
        None,
        Arc::clone(&grant_calls),
        Arc::clone(&alloc_calls),
    )
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let store = CarStore::dir(dir.path());
    store
        .save_credentials(&CarCredentials::Account {
            account_origin: format!("http://{relay_addr}"),
            relay_origin: format!("http://{relay_addr}"),
            account_session_token: "acct-tok".into(),
            installation_id: "inst-401".into(),
            device_name: None,
            holder_machine_id: Some("m-1".into()),
            bot_id: None,
            machines: vec![CarAccountMachine {
                machine_id: "m-1".into(),
                machine_record_id: "rec-1".into(),
                display_name: "Studio Mac".into(),
                enrollment_epoch: "2".into(),
                attach_public_key: machine_identity.public_key.clone(),
                relay_origin: Some(format!("http://{relay_addr}")),
                home_relay_origin: None,
                online: true,
            }],
        })
        .expect("save creds");

    // Seed an expired/revoked cached device token.
    store
        .upsert_device_token(CachedDeviceToken {
            machine_id: "m-1".into(),
            enrollment_epoch: "2".into(),
            device_token: "revoked-stale-token".into(),
            relay_origin: format!("http://{relay_addr}"),
            machine_attach_public_key: machine_identity.public_key.clone(),
        })
        .expect("seed stale token");

    let client = CarClient::new(store.clone());
    let decisions = client
        .list_decisions()
        .await
        .expect("should recover from 401 by evicting and re-granting");
    assert!(decisions.is_empty());
    assert_eq!(grant_calls.load(Ordering::SeqCst), 1);
    assert_eq!(host_state.pair_exchange_calls.load(Ordering::SeqCst), 1);

    // Cached token is now updated to the freshly exchanged token.
    let cache = store.load_device_tokens().expect("load updated cache");
    assert_eq!(
        cache.get("m-1", "2").map(|c| c.device_token.as_str()),
        Some("active-new-token")
    );
}

#[test]
fn ffi_and_jni_wire_json_shapes_match_swift_and_kotlin_decoders() {
    let status = CarBridgeStatus {
        signed_in: true,
        mode: Some("account".into()),
        host_label: Some("Studio Mac".into()),
        live_available: true,
        live_provider: Some("openai".into()),
        pending_decision_count: 2,
        error_code: None,
        error_message: None,
    };
    let ios_status: serde_json::Value =
        serde_json::from_str(&wire_status_json(&status, false)).expect("ios status json");
    assert_eq!(ios_status["signedIn"], true);
    assert_eq!(ios_status["liveAvailable"], true);
    assert_eq!(ios_status["liveProvider"], "openai");

    let android_status: serde_json::Value =
        serde_json::from_str(&wire_status_json(&status, true)).expect("android status json");
    assert_eq!(android_status["liveVoiceAvailable"], true);
    assert_eq!(android_status["liveVoiceProvider"], "openai");

    let turn_json: serde_json::Value = serde_json::from_str(&wire_turn_json(Ok(CarTurnResponse {
        status: "completed".into(),
        reply: "All green.".into(),
        spoken_reply: "All green.".into(),
        thread_id: Some("thr-1".into()),
        request_id: "req-1".into(),
        resolved_decision: None,
    })))
    .expect("turn json");
    assert_eq!(turn_json["ok"], true);
    assert_eq!(turn_json["status"], "completed");
    assert_eq!(turn_json["reply"], "All green.");
    assert_eq!(turn_json["replyText"], "All green.");

    let standby_err: serde_json::Value = serde_json::from_str(&wire_turn_json(Err(
        CarError::standby(Some("m-holder".into()), Some("Office Mac".into())),
    )))
    .expect("standby err json");
    assert_eq!(standby_err["ok"], false);
    assert_eq!(standby_err["status"], "standby");
    assert_eq!(standby_err["errorCode"], "STANDBY");
    assert_eq!(standby_err["holderLabel"], "Office Mac");
    assert_eq!(standby_err["error"]["code"], "SUPERVISOR_STANDBY");
    assert_eq!(standby_err["error"]["details"]["holderLabel"], "Office Mac");

    let decisions_json: serde_json::Value =
        serde_json::from_str(&wire_decisions_json(Ok(vec![CarDecision {
            session_ref: "s-1".into(),
            title: "Build".into(),
            kind: "permission".into(),
            question: "Run?".into(),
            command: Some("make".into()),
            prompt_id: "p-1".into(),
            screen_revision: Some("r-1".into()),
            options: vec!["Allow".into(), "Deny".into()],
        }])))
        .expect("decisions json");
    assert_eq!(decisions_json["ok"], true);
    assert_eq!(decisions_json["decisions"][0]["promptId"], "p-1");

    let messages_json: serde_json::Value =
        serde_json::from_str(&wire_recent_messages_json(Ok(vec![CarRecentMessage {
            turn_id: "t-1".into(),
            thread_id: "thr-1".into(),
            role: "assistant".into(),
            content: "Hello".into(),
            created_at: "2026-12-26T10:00:00Z".into(),
            timestamp_ms: 1798279200000,
        }])))
        .expect("messages json");
    assert_eq!(messages_json["ok"], true);
    assert_eq!(messages_json["messages"][0]["content"], "Hello");

    let answer_json: serde_json::Value =
        serde_json::from_str(&wire_answer_decision_json(Ok(()))).expect("answer json");
    assert_eq!(answer_json["ok"], true);
    assert_eq!(answer_json["status"], "answered");

    let live_json: serde_json::Value =
        serde_json::from_str(&wire_live_start_json(Ok(CarLiveStartResponse {
            session_id: "lv-1".into(),
            provider: "openai".into(),
            transport: "pcm_ws".into(),
            model: "gpt-realtime".into(),
            voice: "marin".into(),
            sample_rate_in_hz: 16_000,
            sample_rate_out_hz: 24_000,
            thread_id: Some("thr-1".into()),
            pending_decision_count: 1,
        })))
        .expect("live start json");
    assert_eq!(live_json["ok"], true);
    assert_eq!(live_json["sessionId"], "lv-1");
    assert_eq!(live_json["sampleRateInHz"], 16_000);
    assert_eq!(live_json["sampleRateOutHz"], 24_000);
}

#[test]
fn a_rejected_request_is_named_by_position_and_never_quoted() {
    let raw = r#"{"sessionRef":"s","promptId":"p","optionIndex":"s3cr3t-token"}"#;
    for raw in [raw, r#""s3cr3t-token""#] {
        let parsed = super::parse_request::<super::client::CarAnswerDecisionRequest>("answer", raw);
        let Err(error) = parsed else {
            panic!("accepted {raw}");
        };
        assert!(!error.message.contains("s3cr3t"), "{}", error.message);
        assert!(error.message.contains("line 1 column"), "{}", error.message);
    }
}
