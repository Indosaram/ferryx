//! Security and privacy matrix (Wave 8, todo 42).
//!
//! Every group plants the synthetic canary [`CANARY`] (never a real credential or pairing PIN)
//! or an equivalent hostile input at a public `ferryx_lib` / `ferryx_hub` boundary and asserts
//! the boundary fails closed. Each refusal is paired with a positive control so no assertion
//! can pass vacuously, and the canary scanner itself is tamper-checked first.
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::Response;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;

use ferryx_lib::agent_accounts::probe_claude::{
    probe_with, ClaudeProbeLaunch, ProbePty, CLAUDE_PROBE_TIMEOUT,
};
use ferryx_lib::agent_accounts::store::validate_account_id;
use ferryx_lib::agent_accounts::{
    AccountError, AccountProvider, AgentAccountStore, ProbeGate, QuotaStatus, UpsertAccountRequest,
};
use ferryx_lib::agent_control::inbox::{
    AnswerPayload, Claim, DeliveryChannel, InboxError, InboxKind, InboxStatus, InboxStore,
    OpenAskRequest,
};
use ferryx_lib::agent_control::secret_seal::{self, RecipientKey, SealError};
use ferryx_lib::agent_control::send_queue::{SendQueueError, SendQueueStore};
use ferryx_lib::ipc::github_pr_write::{
    authorize_write, confirmation_digest, gh_pr_create_args, gh_pr_merge_squash_args,
    write_repo_id, ApprovalLedger, CallerOrigin, WriteAction, WriteConfirmation,
    APPROVAL_RECEIPT_INVALID, AUTONOMOUS_MERGE_FORBIDDEN, CONFIRMATION_DIGEST_MISMATCH,
};
use ferryx_lib::ipc::{IpcError, IpcErrorCode};
use ferryx_lib::notification::capture_guard::{desktop_capture_state, CaptureGuard, CaptureState};
use ferryx_lib::remote::api_catalog;
use ferryx_lib::remote::apns::ApnsPayload;
use ferryx_lib::remote::companion_state::CompanionStateStore;
use ferryx_lib::remote::device_logs::{
    ingest_device_logs, sanitize_upload, validate_device_id, DeviceLogLimits, DeviceLogStore,
    DeviceLogsError, MAX_FILE_BYTES, MAX_PAYLOAD_BYTES, ROTATED_FILES,
};
use ferryx_lib::remote::push::{
    format_agent_push_payload_with_loudness, scrub_push_text, AgentStateNotification, AlertLoudness,
};
use ferryx_lib::remote::relay_server::{relay_router, RelayState};
use ferryx_lib::remote::tcp_forward::{validate_preview_target, PREVIEW_FORWARD_TARGET};
use ferryx_lib::remote::web_login::{
    assert_strict_loopback_peer_and_host, csrf_cookie_name, session_cookie_name,
    web_login_hmac_path, LoopbackGuardError, TicketMintError, WebAuthRejection,
    WebLoginBearerAuthority, WebLoginClock, WebLoginRouteState, WebLoginService, WebRequestAuth,
    CSRF_HEADER, MAX_PENDING_WEB_LOGIN_TICKETS, WEB_LOGIN_TICKET_TTL_SECS,
};
use ferryx_lib::terminal::output_hub::retained_history::{
    query_spans, strip_replay_queries, RetainedHistory, RetentionBudget,
};

/// The synthetic secret every containment check scans for. Never a real credential.
const CANARY: &str = "CANARY_SECRET_9F3A_DO_NOT_LEAK";
const NOW_MS: u64 = 1_800_000_000_000;

fn canary_forms() -> Vec<Vec<u8>> {
    vec![
        CANARY.as_bytes().to_vec(),
        STANDARD.encode(CANARY).into_bytes(),
        URL_SAFE_NO_PAD.encode(CANARY).into_bytes(),
    ]
}

fn leaks(haystack: &[u8]) -> bool {
    canary_forms().iter().any(|needle| {
        haystack
            .windows(needle.len())
            .any(|window| window == needle.as_slice())
    })
}

fn assert_no_canary(label: &str, haystack: &[u8]) {
    assert!(!leaks(haystack), "{label} carries the canary secret");
}

fn assert_no_six_digit_run(label: &str, text: &str) {
    let mut run = 0;
    for byte in text.bytes() {
        run = if byte.is_ascii_digit() { run + 1 } else { 0 };
        assert!(run < 6, "{label} carries a PIN-like six-digit run: {text}");
    }
}

#[test]
fn canary_scanner_trips_on_planted_canary_in_every_encoding() {
    assert!(leaks(format!("prefix {CANARY} suffix").as_bytes()));
    assert!(leaks(
        format!("{{\"v\":\"{}\"}}", STANDARD.encode(CANARY)).as_bytes()
    ));
    assert!(leaks(URL_SAFE_NO_PAD.encode(CANARY).as_bytes()));
    assert!(!leaks(b"CANARY_SECRET_9F3A_DO_NOT_LEA"));
    assert!(!leaks(b"an ordinary log line"));
    let planted =
        std::panic::catch_unwind(|| assert_no_canary("scratch buffer", CANARY.as_bytes()));
    assert!(
        planted.is_err(),
        "the scanner must fail when the canary is present"
    );
    let pin = std::panic::catch_unwind(|| assert_no_six_digit_run("scratch", "pin 123456"));
    assert!(pin.is_err(), "the PIN scanner must fail on a six-digit run");
}

async fn relay_answer(addr: SocketAddr, method: &str, target: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect relay");
    let request = format!(
        "{method} {target} HTTP/1.1\r\nHost: relay.test\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .expect("relay answered within the bound")
        .expect("read response");
    let text = String::from_utf8_lossy(&response);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or_else(|| panic!("no status line for {method} {target}: {text}"));
    (status, text.into_owned())
}

async fn assert_refused_in_plaintext(addr: SocketAddr, method: &str, target: &str) {
    let (status, answer) = relay_answer(addr, method, target).await;
    assert_eq!(status, 426, "{method} {target}: {answer}");
    assert!(
        answer.contains("E2E_REQUIRED"),
        "{method} {target}: {answer}"
    );
}

#[tokio::test]
async fn plaintext_relay_reaches_no_gateway_route() {
    // The catalog is every route the gateway mounts (`api_catalog_tests.rs` holds the two equal),
    // so a team-machine or supervisor route added later is swept without editing this test.
    let routes: Vec<_> = api_catalog::routes().collect();
    for required in [
        ("GET", "/api/v1/agent-history/search"),
        ("POST", "/api/v1/agent-control/team/{opName}"),
        ("POST", "/api/v1/agent-control/inbox/secret"),
        ("GET", "/api/v1/tunnel/tcp"),
        ("POST", "/api/v1/supervisor/peer/read"),
        ("POST", "/api/v1/supervisor/peer/converse"),
        ("POST", "/api/v1/supervisor/peer/control"),
    ] {
        assert!(
            routes
                .iter()
                .any(|route| (route.method, route.path) == required),
            "{required:?} must be part of the sweep"
        );
    }
    assert_eq!(PREVIEW_FORWARD_TARGET, "/api/v1/tunnel/tcp/preview");

    let dir = tempfile::tempdir().expect("relay dir");
    let state = RelayState::new_with_key_store(Vec::new(), dir.path().join("machine_keys.json"))
        .expect("relay state");
    // A connected machine: anything the relay forwarded would be announced on this channel.
    let (generation, mut notices, _grants) = state.register_control_channel("m1".into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind relay");
    let addr = listener.local_addr().expect("relay addr");
    let router = relay_router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });

    // Positive control: the relay is serving, so a refusal below is the route's.
    assert_eq!(relay_answer(addr, "GET", "/healthz").await.0, 200);

    for route in routes {
        let path = route
            .path
            .split('/')
            .map(|part| {
                if part.starts_with('{') {
                    "item-1"
                } else {
                    part
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        let target = format!("/host/m1{path}");
        if path.starts_with("/api/v1/") {
            assert_refused_in_plaintext(addr, route.method, &target).await;
        } else {
            // Outside the gateway API the relay only serves its own static client.
            relay_answer(addr, route.method, &target).await;
        }
    }
    for (method, target) in [
        (
            "GET",
            "/host/m1/api/v1/agent-history/search?q=CANARY_SECRET_9F3A_DO_NOT_LEAK",
        ),
        (
            "GET",
            "/host/m1/api/v1/tunnel/tcp?preview=false&host=169.254.169.254&port=80",
        ),
        (
            "GET",
            "/host/m1/api/v1/tunnel/tcp/preview?host=127.0.0.1&port=3000",
        ),
        (
            "POST",
            "/host/m1/api/v1/agent-control/inbox/../inbox/secret",
        ),
    ] {
        assert_refused_in_plaintext(addr, method, target).await;
    }

    assert!(
        notices.try_recv().is_err(),
        "a plaintext request reached the machine"
    );
    // Positive control: the same channel does announce a session the relay issues.
    assert!(state.issue_session("m1", "tm-control", Some(generation), true));
    assert_eq!(
        notices.try_recv().expect("session notice").session_id,
        "tm-control"
    );
    server.abort();
}

const SECRET_NAME: &str = "DEPLOY_TOKEN";
const MACHINE_KEY: [u8; 32] = [7u8; 32];
const RELAY_SWAPPED_KEY: [u8; 32] = [8u8; 32];

#[test]
fn sealed_secret_is_bound_to_machine_item_and_name() {
    let recipient = RecipientKey::generate();
    let envelope = secret_seal::seal(
        &MACHINE_KEY,
        "item-1",
        SECRET_NAME,
        &recipient.public_bytes(),
        CANARY.as_bytes(),
    )
    .expect("seal");
    let opened = secret_seal::open(&envelope, &MACHINE_KEY, "item-1", SECRET_NAME, &recipient)
        .expect("open");
    assert_eq!(opened.as_slice(), CANARY.as_bytes());
    assert_no_canary(
        "sealed envelope JSON",
        &serde_json::to_vec(&envelope).expect("envelope json"),
    );

    assert_eq!(
        secret_seal::open(
            &envelope,
            &RELAY_SWAPPED_KEY,
            "item-1",
            SECRET_NAME,
            &recipient
        )
        .err(),
        Some(SealError::AadMismatch),
        "a relay that swaps the machine attach key must fail unseal"
    );
    assert_eq!(
        secret_seal::open(&envelope, &MACHINE_KEY, "item-2", SECRET_NAME, &recipient).err(),
        Some(SealError::AadMismatch)
    );
    assert_eq!(
        secret_seal::open(&envelope, &MACHINE_KEY, "item-1", "OTHER_TOKEN", &recipient).err(),
        Some(SealError::AadMismatch)
    );
    assert_eq!(
        secret_seal::open(
            &envelope,
            &MACHINE_KEY,
            "item-1",
            SECRET_NAME,
            &RecipientKey::generate()
        )
        .err(),
        Some(SealError::Decrypt),
        "only the asking CLI's ephemeral key opens the envelope"
    );

    let mut tampered = envelope.clone();
    let mut ciphertext = STANDARD
        .decode(&tampered.ciphertext_b64)
        .expect("ciphertext b64");
    ciphertext[0] ^= 0x01;
    tampered.ciphertext_b64 = STANDARD.encode(ciphertext);
    assert_eq!(
        secret_seal::open(&tampered, &MACHINE_KEY, "item-1", SECRET_NAME, &recipient).err(),
        Some(SealError::Decrypt)
    );

    let mut forged_aad = envelope.clone();
    forged_aad.aad_sha256 = secret_seal::aad_sha256_hex(b"forged");
    assert_eq!(
        secret_seal::open(&forged_aad, &MACHINE_KEY, "item-1", SECRET_NAME, &recipient).err(),
        Some(SealError::AadMismatch)
    );

    let mut zero_sender = envelope.clone();
    zero_sender.sender_ephemeral_pubkey_b64 = STANDARD.encode([0u8; 32]);
    assert_eq!(
        secret_seal::open(
            &zero_sender,
            &MACHINE_KEY,
            "item-1",
            SECRET_NAME,
            &recipient
        )
        .err(),
        Some(SealError::LowOrderPoint)
    );
    assert_eq!(
        secret_seal::seal(
            &MACHINE_KEY,
            "item-1",
            SECRET_NAME,
            &[0u8; 32],
            CANARY.as_bytes()
        )
        .err()
        .map(|e| e.code()),
        Some(SealError::LowOrderPoint.code()),
        "sealing to the all-zero low-order point is refused"
    );

    let mut future = envelope;
    future.version = 2;
    assert_eq!(
        secret_seal::open(&future, &MACHINE_KEY, "item-1", SECRET_NAME, &recipient).err(),
        Some(SealError::UnsupportedVersion)
    );
}

#[test]
fn secret_request_flow_keeps_canary_out_of_companion_state_and_mail() {
    let dir = tempfile::tempdir().expect("companion dir");
    let state_path = dir.path().join("team-machine-state.v1.json");
    let store =
        Arc::new(CompanionStateStore::open(state_path.clone()).expect("open companion store"));
    let inbox = InboxStore::new(store.clone());
    let recipient = RecipientKey::generate();
    let item = inbox
        .open_ask(
            OpenAskRequest {
                request_id: "tm-secret-request-1".into(),
                session_id: "daemon-session:tm-secret".into(),
                kind: InboxKind::SecretRequest {
                    secret_name: SECRET_NAME.into(),
                    ephemeral_pubkey_b64: recipient.public_b64(),
                    machine_attach_pubkey_b64: STANDARD.encode(MACHINE_KEY),
                },
                question: "Provide the deploy token".into(),
                options: Vec::new(),
                blocking: true,
                replace_key: None,
            },
            NOW_MS,
        )
        .expect("open secret ask");
    let item_id = item.item_id.clone();

    let plain = inbox.answer_ask(
        &item_id,
        "answer-plain",
        AnswerPayload {
            answer: Some(CANARY.into()),
            sealed_payload: None,
        },
        NOW_MS + 1,
    );
    assert!(
        matches!(plain, Err(InboxError::InvalidRequest)),
        "plaintext secret answers are refused"
    );

    let swapped = secret_seal::seal(
        &RELAY_SWAPPED_KEY,
        &item_id,
        SECRET_NAME,
        &recipient.public_bytes(),
        CANARY.as_bytes(),
    )
    .expect("seal under swapped key");
    let refused = inbox.answer_ask(
        &item_id,
        "answer-mitm",
        AnswerPayload {
            answer: None,
            sealed_payload: Some(swapped),
        },
        NOW_MS + 2,
    );
    assert!(matches!(refused, Err(InboxError::AadMismatch)));

    let envelope = secret_seal::seal(
        &MACHINE_KEY,
        &item_id,
        SECRET_NAME,
        &recipient.public_bytes(),
        CANARY.as_bytes(),
    )
    .expect("seal");
    let won = inbox.answer_ask(
        &item_id,
        "answer-1",
        AnswerPayload {
            answer: None,
            sealed_payload: Some(envelope.clone()),
        },
        NOW_MS + 3,
    );
    assert!(
        matches!(won, Ok(Claim::Won(_))),
        "the sealed answer is recorded"
    );
    let replay = inbox.answer_ask(
        &item_id,
        "answer-1",
        AnswerPayload {
            answer: None,
            sealed_payload: Some(envelope),
        },
        NOW_MS + 4,
    );
    assert!(matches!(replay, Ok(Claim::Replayed(_))));

    let answered = inbox.get(&item_id).expect("answered item");
    assert_eq!(answered.status, InboxStatus::Answered);
    assert_eq!(
        answered.delivery_channel,
        Some(DeliveryChannel::SecretCliOnly)
    );
    assert!(
        answered.mail_key.is_none(),
        "a secret answer never gets a mail key"
    );

    assert!(matches!(
        inbox.claim_delivery_channel(&item_id, DeliveryChannel::IdleMailbox),
        Err(InboxError::SecretMailForbidden)
    ));
    let queue = SendQueueStore::new(store.clone());
    assert!(matches!(
        queue.enqueue_inbox_mail(&inbox, &item_id, NOW_MS + 5),
        Err(SendQueueError::SecretMailForbidden)
    ));
    assert!(
        queue.rows().expect("queue rows").is_empty(),
        "no send-queue row exists for a secret"
    );

    let sealed = answered
        .answer_record
        .as_ref()
        .and_then(|record| record.sealed_payload.clone())
        .expect("sealed payload");
    let opened = secret_seal::open(&sealed, &MACHINE_KEY, &item_id, SECRET_NAME, &recipient)
        .expect("cli opens");
    assert_eq!(opened.as_slice(), CANARY.as_bytes());

    assert_no_canary(
        "companion state JSON on disk",
        &std::fs::read(&state_path).expect("read companion state"),
    );
    assert_no_canary(
        "serialized inbox item",
        &serde_json::to_vec(&answered).expect("item json"),
    );

    inbox
        .mark_caller_detached(&item_id, NOW_MS + 6)
        .expect("detach");
    let expired = inbox.get(&item_id).expect("expired item");
    assert_eq!(expired.status, InboxStatus::ExpiredCallerGone);
    assert!(expired.answer_record.is_none());
    assert_no_canary(
        "companion state after detach",
        &std::fs::read(&state_path).expect("read companion state"),
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state_path)
            .expect("state metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "companion state is owner-only");
    }
}

const PORT: u16 = 47_123;
const FAKE_BEARER: &str = "tm-security-synthetic-device-bearer";
const DEVICE_ID: &str = "tm-device-1";

struct ManualClock(AtomicU64);

impl ManualClock {
    fn advance_ms(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl WebLoginClock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct FakeAuthority;

impl WebLoginBearerAuthority for FakeAuthority {
    fn device_for_bearer(&self, token: &str) -> Option<String> {
        (token == FAKE_BEARER).then(|| DEVICE_ID.to_string())
    }
}

struct WebFixture {
    _dir: tempfile::TempDir,
    key_path: PathBuf,
    clock: Arc<ManualClock>,
    state: WebLoginRouteState,
}

fn web_fixture() -> WebFixture {
    let dir = tempfile::tempdir().expect("web login dir");
    let key_path = web_login_hmac_path(dir.path());
    let clock = Arc::new(ManualClock(AtomicU64::new(NOW_MS)));
    let service_clock: Arc<dyn WebLoginClock> = clock.clone();
    let service = WebLoginService::load_or_create(key_path.clone(), service_clock)
        .expect("web login service");
    let state = WebLoginRouteState {
        service: Arc::new(service),
        authority: Arc::new(FakeAuthority),
        bound_port: PORT,
    };
    WebFixture {
        _dir: dir,
        key_path,
        clock,
        state,
    }
}

fn loopback_peer() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 50_000))
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    map
}

fn host() -> String {
    format!("127.0.0.1:{PORT}")
}

fn origin() -> String {
    format!("http://127.0.0.1:{PORT}")
}

fn set_cookies(response: &Response) -> Vec<String> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().expect("ascii cookie").to_string())
        .collect()
}

fn cookie_value(set_cookie: &str) -> String {
    set_cookie
        .split(';')
        .next()
        .and_then(|pair| pair.split_once('='))
        .map(|(_, value)| value.to_string())
        .expect("cookie pair")
}

fn exchange_body(ticket: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "ticket": ticket })).expect("exchange body")
}

fn sign_in(fx: &WebFixture) -> (String, String) {
    let minted = fx.state.service.mint_ticket(DEVICE_ID, PORT).expect("mint");
    let response = fx.state.exchange_response(
        loopback_peer(),
        &headers(&[("host", &host()), ("origin", &origin())]),
        &exchange_body(&minted.ticket),
    );
    assert_eq!(response.status(), StatusCode::OK);
    let cookies = set_cookies(&response);
    let session = cookies
        .iter()
        .find(|c| c.starts_with(&format!("{}=", session_cookie_name(PORT))))
        .expect("session cookie");
    let csrf = cookies
        .iter()
        .find(|c| c.starts_with(&format!("{}=", csrf_cookie_name(PORT))))
        .expect("csrf cookie");
    (cookie_value(session), cookie_value(csrf))
}

fn cookie_header(session: &str, csrf: &str) -> String {
    format!(
        "{}={session}; {}={csrf}",
        session_cookie_name(PORT),
        csrf_cookie_name(PORT)
    )
}

#[test]
fn web_login_tickets_are_short_lived_single_use_and_capped() {
    assert_eq!(WEB_LOGIN_TICKET_TTL_SECS, 60);
    assert_eq!(MAX_PENDING_WEB_LOGIN_TICKETS, 256);
    let fx = web_fixture();
    let exchange_headers = headers(&[("host", &host()), ("origin", &origin())]);

    let minted = fx.state.service.mint_ticket(DEVICE_ID, PORT).expect("mint");
    assert!(
        !format!("{minted:?}").contains(&minted.ticket),
        "Debug never prints the ticket"
    );
    let first = fx.state.exchange_response(
        loopback_peer(),
        &exchange_headers,
        &exchange_body(&minted.ticket),
    );
    assert_eq!(first.status(), StatusCode::OK);
    let cookies = set_cookies(&first);
    let session = cookies
        .iter()
        .find(|c| c.starts_with(&format!("{}=", session_cookie_name(PORT))))
        .expect("session cookie");
    for attribute in ["HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(
            session.contains(attribute),
            "session cookie lacks {attribute}: {session}"
        );
    }
    for cookie in &cookies {
        assert!(
            !cookie.to_ascii_lowercase().contains("domain="),
            "cookies carry no Domain: {cookie}"
        );
    }
    let replay = fx.state.exchange_response(
        loopback_peer(),
        &exchange_headers,
        &exchange_body(&minted.ticket),
    );
    assert_eq!(
        replay.status(),
        StatusCode::UNAUTHORIZED,
        "a ticket is redeemable once"
    );

    let live = fx
        .state
        .service
        .mint_ticket(DEVICE_ID, PORT)
        .expect("mint live");
    let stale = fx
        .state
        .service
        .mint_ticket(DEVICE_ID, PORT)
        .expect("mint stale");
    fx.clock.advance_ms(WEB_LOGIN_TICKET_TTL_SECS * 1000 - 1);
    assert_eq!(
        fx.state
            .exchange_response(
                loopback_peer(),
                &exchange_headers,
                &exchange_body(&live.ticket)
            )
            .status(),
        StatusCode::OK
    );
    fx.clock.advance_ms(1);
    assert_eq!(
        fx.state
            .exchange_response(
                loopback_peer(),
                &exchange_headers,
                &exchange_body(&stale.ticket)
            )
            .status(),
        StatusCode::UNAUTHORIZED,
        "a ticket expires after 60 s"
    );

    let mint_headers = headers(&[
        ("host", &host()),
        ("authorization", &format!("Bearer {FAKE_BEARER}")),
    ]);
    for _ in 0..MAX_PENDING_WEB_LOGIN_TICKETS {
        fx.state
            .service
            .mint_ticket(DEVICE_ID, PORT)
            .expect("mint under cap");
    }
    assert_eq!(
        fx.state.service.mint_ticket(DEVICE_ID, PORT).err(),
        Some(TicketMintError::TooManyPending)
    );
    assert_eq!(
        fx.state
            .mint_ticket_response(loopback_peer(), &mint_headers)
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    fx.clock.advance_ms(WEB_LOGIN_TICKET_TTL_SECS * 1000);
    assert_eq!(
        fx.state
            .mint_ticket_response(loopback_peer(), &mint_headers)
            .status(),
        StatusCode::OK
    );

    let no_bearer = headers(&[("host", &host())]);
    assert_eq!(
        fx.state
            .mint_ticket_response(loopback_peer(), &no_bearer)
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let lan_peer: SocketAddr = "192.168.1.50:50000".parse().expect("lan peer");
    assert_eq!(
        fx.state
            .mint_ticket_response(lan_peer, &mint_headers)
            .status(),
        StatusCode::FORBIDDEN
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&fx.key_path)
            .expect("key metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the cookie signing key is owner-only");
    }
}

#[test]
fn web_login_ticket_only_travels_in_the_fragment() {
    let fx = web_fixture();
    let page_headers = headers(&[("host", &host())]);
    let ok = fx
        .state
        .bootstrap_page_response(loopback_peer(), &page_headers, None);
    assert_eq!(ok.status(), StatusCode::OK);
    assert!(ok.headers().get(header::CONTENT_SECURITY_POLICY).is_some());
    for query in ["ticket=abc", "x=1&ticket=abc", "ticket"] {
        assert_eq!(
            fx.state
                .bootstrap_page_response(loopback_peer(), &page_headers, Some(query))
                .status(),
            StatusCode::BAD_REQUEST,
            "?{query} must be refused"
        );
    }
}

#[test]
fn web_login_exchange_rejects_rebinding_cross_origin_relay_and_remote_peers() {
    let fx = web_fixture();
    let attempt = |peer: SocketAddr, pairs: &[(&str, &str)]| {
        let minted = fx.state.service.mint_ticket(DEVICE_ID, PORT).expect("mint");
        fx.state
            .exchange_response(peer, &headers(pairs), &exchange_body(&minted.ticket))
            .status()
    };
    let host = host();
    let origin = origin();
    let hostile_host = format!("attacker.example:{PORT}");
    let rebinding_host = format!("127.0.0.1.nip.io:{PORT}");
    let localhost_host = format!("localhost:{PORT}");
    let lan_peer: SocketAddr = "10.0.0.5:50000".parse().expect("lan peer");
    for (label, peer, pairs) in [
        (
            "hostile host",
            loopback_peer(),
            vec![("host", hostile_host.as_str()), ("origin", origin.as_str())],
        ),
        (
            "rebinding host",
            loopback_peer(),
            vec![
                ("host", rebinding_host.as_str()),
                ("origin", origin.as_str()),
            ],
        ),
        (
            "localhost host",
            loopback_peer(),
            vec![
                ("host", localhost_host.as_str()),
                ("origin", origin.as_str()),
            ],
        ),
        (
            "cross origin",
            loopback_peer(),
            vec![
                ("host", host.as_str()),
                ("origin", "http://attacker.example"),
            ],
        ),
        (
            "missing origin",
            loopback_peer(),
            vec![("host", host.as_str())],
        ),
        (
            "relay tunnel",
            loopback_peer(),
            vec![
                ("host", host.as_str()),
                ("origin", origin.as_str()),
                ("x-ferryx-relay-tunnel", "1"),
            ],
        ),
        (
            "forwarded",
            loopback_peer(),
            vec![
                ("host", host.as_str()),
                ("origin", origin.as_str()),
                ("x-forwarded-for", "203.0.113.9"),
            ],
        ),
        (
            "non-loopback peer",
            lan_peer,
            vec![("host", host.as_str()), ("origin", origin.as_str())],
        ),
    ] {
        assert_eq!(attempt(peer, &pairs), StatusCode::FORBIDDEN, "{label}");
    }
    assert_eq!(
        attempt(
            loopback_peer(),
            &[("host", host.as_str()), ("origin", origin.as_str())]
        ),
        StatusCode::OK,
        "positive control"
    );
    let v6_peer: SocketAddr = "[::1]:50000".parse().expect("v6 peer");
    let v6_host = format!("[::1]:{PORT}");
    let v6_origin = format!("http://[::1]:{PORT}");
    assert_eq!(
        assert_strict_loopback_peer_and_host(
            v6_peer,
            &headers(&[("host", &v6_host), ("origin", &v6_origin)]),
            PORT,
            true
        ),
        Ok(())
    );
    assert_eq!(
        assert_strict_loopback_peer_and_host(
            loopback_peer(),
            &headers(&[("host", &host), ("host", &host)]),
            PORT,
            false
        ),
        Err(LoopbackGuardError::HostMismatch),
        "a repeated Host header is refused"
    );
}

#[test]
fn web_login_cookie_requires_csrf_origin_and_dies_on_rotation() {
    let fx = web_fixture();
    let (session, csrf) = sign_in(&fx);
    let cookie = cookie_header(&session, &csrf);
    let host = host();
    let origin = origin();
    let auth = |peer: SocketAddr, method: &Method, ws: bool, pairs: &[(&str, &str)]| {
        fx.state
            .service
            .authenticate_request(peer, method, ws, &headers(pairs), PORT)
    };

    let read = auth(
        loopback_peer(),
        &Method::GET,
        false,
        &[("host", &host), ("cookie", &cookie)],
    );
    assert!(
        matches!(read, Ok(WebRequestAuth::Cookie(_))),
        "positive control: {read:?}"
    );
    let write_ok = auth(
        loopback_peer(),
        &Method::POST,
        false,
        &[
            ("host", &host),
            ("origin", &origin),
            ("cookie", &cookie),
            (CSRF_HEADER, &csrf),
        ],
    );
    assert!(
        matches!(write_ok, Ok(WebRequestAuth::Cookie(_))),
        "positive control: {write_ok:?}"
    );
    assert!(
        !format!("{write_ok:?}").contains(&csrf),
        "Debug never prints the CSRF nonce"
    );

    let tampered_csrf = format!("{csrf}x");
    for (label, pairs) in [
        (
            "missing csrf",
            vec![
                ("host", host.as_str()),
                ("origin", origin.as_str()),
                ("cookie", cookie.as_str()),
            ],
        ),
        (
            "tampered csrf",
            vec![
                ("host", host.as_str()),
                ("origin", origin.as_str()),
                ("cookie", cookie.as_str()),
                (CSRF_HEADER, tampered_csrf.as_str()),
            ],
        ),
        (
            "cross-origin post",
            vec![
                ("host", host.as_str()),
                ("origin", "http://attacker.example"),
                ("cookie", cookie.as_str()),
                (CSRF_HEADER, csrf.as_str()),
            ],
        ),
    ] {
        assert_eq!(
            auth(loopback_peer(), &Method::POST, false, &pairs).err(),
            Some(WebAuthRejection::Forbidden),
            "{label}"
        );
    }
    assert_eq!(
        auth(
            loopback_peer(),
            &Method::GET,
            true,
            &[
                ("host", &host),
                ("origin", "http://attacker.example"),
                ("cookie", &cookie)
            ]
        )
        .err(),
        Some(WebAuthRejection::Forbidden),
        "cross-origin WebSocket upgrade"
    );
    assert!(auth(
        loopback_peer(),
        &Method::GET,
        true,
        &[("host", &host), ("origin", &origin), ("cookie", &cookie)]
    )
    .is_ok());

    let lan_peer: SocketAddr = "192.168.1.50:50000".parse().expect("lan peer");
    let hostile_host = format!("attacker.example:{PORT}");
    for (label, peer, pairs) in [
        (
            "relay tunnel header",
            loopback_peer(),
            vec![
                ("host", host.as_str()),
                ("cookie", cookie.as_str()),
                ("x-ferryx-relay-tunnel", "1"),
            ],
        ),
        (
            "non-loopback peer",
            lan_peer,
            vec![("host", host.as_str()), ("cookie", cookie.as_str())],
        ),
        (
            "hostile host",
            loopback_peer(),
            vec![("host", hostile_host.as_str()), ("cookie", cookie.as_str())],
        ),
    ] {
        assert_eq!(
            auth(peer, &Method::GET, false, &pairs).err(),
            Some(WebAuthRejection::Unauthorized),
            "{label}"
        );
    }
    let other_port = fx.state.service.authenticate_request(
        loopback_peer(),
        &Method::GET,
        false,
        &headers(&[
            ("host", &format!("127.0.0.1:{}", PORT + 1)),
            ("cookie", &cookie),
        ]),
        PORT + 1,
    );
    assert_eq!(
        other_port.err(),
        Some(WebAuthRejection::Unauthorized),
        "cookie is bound to its port"
    );

    let before = fx.state.service.active_key_id();
    let after = fx.state.service.rotate_key().expect("rotate");
    assert_eq!(after, before + 1);
    assert_eq!(
        auth(
            loopback_peer(),
            &Method::GET,
            false,
            &[("host", &host), ("cookie", &cookie)]
        )
        .err(),
        Some(WebAuthRejection::Unauthorized),
        "rotation revokes every cookie immediately"
    );
    assert_eq!(
        fx.state
            .session_status_response(
                loopback_peer(),
                &headers(&[("host", &host), ("cookie", &cookie)])
            )
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let (fresh_session, fresh_csrf) = sign_in(&fx);
    let fresh_cookie = cookie_header(&fresh_session, &fresh_csrf);
    assert!(auth(
        loopback_peer(),
        &Method::GET,
        false,
        &[("host", &host), ("cookie", &fresh_cookie)]
    )
    .is_ok());
}

#[test]
fn preview_target_accepts_only_literal_loopback() {
    for (host, port) in [
        (None, 3000),
        (Some("127.0.0.1"), 3000),
        (Some("[::1]"), 5173),
        (Some("::1"), 5173),
        (Some(" 127.0.0.1 "), 1),
    ] {
        let addr =
            validate_preview_target(host, port).unwrap_or_else(|error| panic!("{host:?}: {error}"));
        assert!(addr.ip().is_loopback());
        assert_eq!(addr.port(), port);
    }
    for host in [
        "localhost",
        "LOCALHOST",
        "169.254.169.254",
        "10.0.0.1",
        "192.168.1.1",
        "0.0.0.0",
        "[::]",
        "0x7f000001",
        "2130706433",
        "0177.0.0.1",
        "127.1",
        "127.0.0.2",
        "::ffff:127.0.0.1",
        "[::ffff:127.0.0.1]",
        "127.0.0.1.nip.io",
        "example.com",
        "http://127.0.0.1",
        "127.0.0.1:80",
        "[::1",
        "",
    ] {
        assert!(
            validate_preview_target(Some(host), 3000).is_err(),
            "{host:?} must be refused"
        );
    }
    assert!(
        validate_preview_target(Some("127.0.0.1"), 0).is_err(),
        "port 0 is refused"
    );
}

#[tokio::test]
async fn device_log_upload_rejects_traversal_oversize_and_strips_secrets() {
    for bad in [
        "../evil",
        "..",
        "a/b",
        "a\\b",
        "evil.jsonl",
        "",
        "x".repeat(65).as_str(),
        "dev ice",
        "dev\u{0}ice",
    ] {
        assert_eq!(
            validate_device_id(bad).err(),
            Some(DeviceLogsError::InvalidDeviceId),
            "{bad:?}"
        );
    }
    assert!(validate_device_id("phone-1_A").is_ok());

    let dir = tempfile::tempdir().expect("device log dir");
    let traversal = ingest_device_logs(
        dir.path().to_path_buf(),
        "../evil",
        bytes::Bytes::from_static(b"{}"),
    )
    .await;
    assert_eq!(
        traversal.as_ref().err().map(DeviceLogsError::status),
        Some(StatusCode::BAD_REQUEST)
    );
    let oversized = vec![b' '; MAX_PAYLOAD_BYTES + 1];
    assert_eq!(MAX_PAYLOAD_BYTES, 256 * 1024);
    let too_large = ingest_device_logs(
        dir.path().to_path_buf(),
        "phone-1",
        bytes::Bytes::from(oversized),
    )
    .await;
    assert_eq!(
        too_large.as_ref().err(),
        Some(&DeviceLogsError::PayloadTooLarge)
    );
    assert_eq!(
        too_large.err().map(|e| e.status()),
        Some(StatusCode::PAYLOAD_TOO_LARGE)
    );
    assert!(
        !dir.path().join("logs").exists(),
        "a refused upload never touches the disk"
    );

    let body = serde_json::to_vec(&serde_json::json!({
        "schema": 1,
        "events": [
            {
                "kind": "route_race_fail",
                "atMs": 1,
                "code": "DIRECT_ROUTE_UNAVAILABLE",
                "route": "relay",
                "token": CANARY,
                "url": format!("https://relay.example/attach?token={CANARY}"),
                "pin": "482913",
                "read": format!("https://relay.example/?t={CANARY}"),
            },
            { "kind": "attach_dial", "atMs": 2, "code": "PAIR_482913", "read": "attach.ok" },
            { "kind": "exfiltrate", "atMs": 3, "payload": CANARY },
        ],
    }))
    .expect("upload body");
    let (kept, dropped) = sanitize_upload(&body).expect("sanitize");
    assert_eq!((kept.len(), dropped), (2, 1));
    let kept_json = serde_json::to_string(&kept).expect("kept json");
    assert_no_canary("sanitized device log events", kept_json.as_bytes());
    assert_no_six_digit_run("sanitized device log events", &kept_json);
    for key in ["token", "url", "pin", "payload"] {
        assert!(
            !kept_json.contains(&format!("\"{key}\"")),
            "non-allowlisted key {key} survived: {kept_json}"
        );
    }
    assert!(
        kept_json.contains("DIRECT_ROUTE_UNAVAILABLE") && kept_json.contains("attach.ok"),
        "positive control: {kept_json}"
    );
}

#[cfg(unix)]
#[test]
fn device_log_store_rotates_three_private_generations_and_refuses_symlinks() {
    use std::os::unix::fs::PermissionsExt;
    assert_eq!((MAX_FILE_BYTES, ROTATED_FILES), (1024 * 1024, 3));
    let dir = tempfile::tempdir().expect("device log dir");
    let limits = DeviceLogLimits {
        max_file_bytes: 200,
        rotated_files: 3,
        ..DeviceLogLimits::default()
    };
    let store = DeviceLogStore::with_limits(dir.path(), limits);
    let event = serde_json::json!({ "kind": "tunnel_open", "atMs": 1_700_000_000_000u64, "route": "relay" });
    for _ in 0..40 {
        store
            .append(
                "phone-1",
                std::slice::from_ref(&event),
                std::time::SystemTime::now(),
            )
            .expect("append");
    }
    let root = store.root().to_path_buf();
    assert!(root.join("phone-1.jsonl").exists());
    assert!(root.join("phone-1.jsonl.1").exists());
    assert!(
        root.join("phone-1.jsonl.2").exists(),
        "rotation keeps three generations"
    );
    assert!(
        !root.join("phone-1.jsonl.3").exists(),
        "no fourth generation survives"
    );
    assert_eq!(
        std::fs::metadata(&root).expect("root").permissions().mode() & 0o777,
        0o700
    );
    for generation in ["phone-1.jsonl", "phone-1.jsonl.1", "phone-1.jsonl.2"] {
        let meta = std::fs::metadata(root.join(generation)).expect("generation");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{generation}");
        assert!(meta.len() <= 200, "{generation} exceeds the per-file bound");
    }

    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, b"untouched").expect("outside file");
    std::os::unix::fs::symlink(&outside, root.join("phone-2.jsonl")).expect("symlink");
    assert!(matches!(
        store.append(
            "phone-2",
            std::slice::from_ref(&event),
            std::time::SystemTime::now()
        ),
        Err(DeviceLogsError::Storage(_))
    ));
    assert_eq!(std::fs::read(&outside).expect("outside"), b"untouched");
}

#[test]
fn push_payloads_scrub_paths_tokens_queries_pins_and_hidden_characters() {
    let raw = AgentStateNotification {
        agent_id: "daemon-session:tm\u{202e}1".into(),
        agent_name: "PIN 482913 ready\u{202e}\u{2066}\u{0007}".into(),
        worktree: Some(format!(
            "https://user:pw@example.com/cb?token={CANARY}#{CANARY}"
        )),
        state: "decision".into(),
        title: format!("Authorization: Bearer {CANARY}"),
        body: format!("wrote /home/alice/.ssh/{CANARY} now"),
        url: Some("https://evil.example/?panel=x".into()),
    };
    let public = raw.public();
    let web = format_agent_push_payload_with_loudness(&public, AlertLoudness::TimeSensitive)
        .expect("web push payload");
    let apns = ApnsPayload::alert(
        &public.title,
        &public.body,
        public.url.clone(),
        Some(public.agent_id.clone()),
        AlertLoudness::TimeSensitive,
    )
    .to_json()
    .expect("apns payload");
    for (label, payload) in [("Web Push", &web), ("APNs", &apns)] {
        assert_no_canary(label, payload.as_bytes());
        assert_no_six_digit_run(label, payload);
        for hidden in ['\u{202e}', '\u{2066}', '\u{0007}'] {
            assert!(!payload.contains(hidden), "{label} carries {hidden:?}");
        }
        assert!(
            !payload.contains("/home/alice"),
            "{label} carries a host path"
        );
        assert!(
            !payload.contains("evil.example"),
            "{label} carries a foreign tap target"
        );
        assert!(!payload.contains("pw@"), "{label} carries URL credentials");
    }
    assert!(
        public.title.contains("[redacted]"),
        "positive control: {}",
        public.title
    );
    assert!(
        public.body.contains("[redacted-path]"),
        "positive control: {}",
        public.body
    );
    assert_eq!(public.worktree.as_deref(), Some("https://example.com/cb"));
    assert!(public.url.is_none());
    assert_eq!(scrub_push_text("code 123456,"), "code [redacted],");
    assert_eq!(scrub_push_text("plain words"), "plain words");
}

#[test]
fn desktop_capture_guard_never_reports_not_recording() {
    assert_eq!(desktop_capture_state(), CaptureState::Unknown);
    for state in [CaptureState::Active, CaptureState::Unknown] {
        let wire = serde_json::to_string(&state).expect("state json");
        assert!(!wire.to_ascii_lowercase().contains("not"), "{wire}");
    }
    assert_eq!(
        CaptureState::from_client_report(Some(false)),
        CaptureState::Unknown
    );
    assert_eq!(
        CaptureState::from_client_report(None),
        CaptureState::Unknown
    );
    assert_eq!(
        CaptureState::from_client_report(Some(true)),
        CaptureState::Active
    );
    assert!(CaptureGuard::from_report(Some(true), None).suppresses_alerts());
    assert!(CaptureGuard::from_report(None, Some(true)).suppresses_alerts());
    assert!(!CaptureGuard::from_report(Some(false), Some(false)).suppresses_alerts());
}

fn upsert(id: &str, provider: AccountProvider, opt_in: Option<bool>) -> UpsertAccountRequest {
    UpsertAccountRequest {
        id: id.into(),
        provider,
        label: None,
        enabled: None,
        claude_usage_probe_opt_in: opt_in,
    }
}

#[test]
fn account_store_refuses_traversal_raw_home_dirs_and_defaults_probe_off() {
    for bad in [
        "../evil",
        "..",
        ".hidden",
        "a/b",
        "a\\b",
        "C:",
        "con",
        "LPT1",
        "",
        "x".repeat(65).as_str(),
    ] {
        assert!(
            matches!(
                validate_account_id(bad),
                Err(AccountError::InvalidAccountId)
            ),
            "{bad:?}"
        );
    }
    let raw_home = r#"{"id":"work","provider":"claude","homeDir":"/etc"}"#;
    assert!(
        serde_json::from_str::<UpsertAccountRequest>(raw_home).is_err(),
        "a raw homeDir is refused"
    );
    assert!(
        serde_json::from_str::<UpsertAccountRequest>(r#"{"id":"work","provider":"claude"}"#)
            .is_ok()
    );

    let dir = tempfile::tempdir().expect("account dir");
    let store = AgentAccountStore::new(dir.path());
    let claude = store
        .upsert(upsert("work", AccountProvider::Claude, None), NOW_MS)
        .expect("claude profile");
    assert!(
        !claude.claude_usage_probe_opt_in,
        "the hidden probe defaults off"
    );
    let codex = store
        .upsert(
            upsert("codex-1", AccountProvider::Codex, Some(true)),
            NOW_MS,
        )
        .expect("codex profile");
    assert!(
        !codex.claude_usage_probe_opt_in,
        "only Claude profiles can opt in"
    );
    let stored = std::fs::read(store.path()).expect("store file");
    assert!(
        !String::from_utf8_lossy(&stored).contains(&*dir.path().to_string_lossy()),
        "the store never persists an absolute home path"
    );

    let spawns = AtomicUsize::new(0);
    let spawn = |_: &ClaudeProbeLaunch| -> std::io::Result<Box<dyn ProbePty>> {
        spawns.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "synthetic: no claude binary",
        ))
    };
    let home = store.ensure_home("work").expect("home");
    let snapshot = probe_with(
        &claude,
        &home,
        NOW_MS,
        &ProbeGate::new(),
        CLAUDE_PROBE_TIMEOUT,
        &spawn,
    );
    assert_eq!(snapshot.status, QuotaStatus::ProbeDisabled);
    assert_eq!(
        spawns.load(Ordering::SeqCst),
        0,
        "an opted-out profile spawns nothing"
    );

    let opted = store
        .upsert(upsert("work", AccountProvider::Claude, Some(true)), NOW_MS)
        .expect("opt in");
    assert!(opted.claude_usage_probe_opt_in);
    let _ = probe_with(
        &opted,
        &home,
        NOW_MS,
        &ProbeGate::new(),
        CLAUDE_PROBE_TIMEOUT,
        &spawn,
    );
    assert_eq!(
        spawns.load(Ordering::SeqCst),
        1,
        "positive control: an opted-in profile probes once"
    );
}

#[cfg(unix)]
#[test]
fn account_store_files_are_private_and_symlinked_homes_are_refused() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| {
        std::fs::symlink_metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    };

    let dir = tempfile::tempdir().expect("account dir");
    let data = dir.path().join("data");
    std::fs::create_dir(&data).expect("data dir");
    let store = AgentAccountStore::new(&data);
    store
        .upsert(upsert("work", AccountProvider::Claude, None), NOW_MS)
        .expect("profile");
    assert_eq!(mode(&store.path()), 0o600);
    assert_eq!(mode(&data), 0o700);
    assert_eq!(mode(&data.join("account-homes")), 0o700);
    assert_eq!(mode(&data.join("account-homes").join("work")), 0o700);

    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).expect("outside dir");
    std::os::unix::fs::symlink(&outside, data.join("account-homes").join("evil"))
        .expect("home symlink");
    assert!(matches!(
        store.ensure_home("evil"),
        Err(AccountError::HomeRejected)
    ));
    assert!(matches!(
        store.existing_home("evil"),
        Err(AccountError::HomeRejected)
    ));

    let linked = dir.path().join("linked");
    std::fs::create_dir(&linked).expect("linked data dir");
    std::os::unix::fs::symlink(&outside, linked.join("account-homes")).expect("root symlink");
    let linked_store = AgentAccountStore::new(&linked);
    assert!(matches!(
        linked_store.ensure_home("work"),
        Err(AccountError::HomeRejected)
    ));
    assert!(
        !outside.join("work").exists(),
        "nothing is created through a symlinked homes root"
    );
}

#[cfg(unix)]
mod guard {
    use super::NOW_MS;
    use ferryx_lib::ssh::helper_runtime::agent_guard_core::{
        evaluate, load_effective_rules, CheckoutContext, GuardAction, GuardRule, GuardRuleSnapshot,
        Severity,
    };
    use std::path::{Path, PathBuf};

    fn decide(command: &str) -> GuardAction {
        let resolve = |path: &Path| -> Option<PathBuf> {
            let text = path.to_string_lossy();
            match text.strip_prefix("/repo/link") {
                Some(rest) => Some(PathBuf::from(format!("/etc{rest}"))),
                None => Some(path.to_path_buf()),
            }
        };
        let cwd = Path::new("/repo");
        let context = CheckoutContext {
            cwd,
            primary_checkout: Some(cwd),
            resolve_path: &resolve,
        };
        evaluate(command, "shell", &context, &[], |_| Some(false)).action
    }

    #[test]
    fn quoting_symlinks_nesting_and_recursion_fail_closed() {
        for command in [
            "\"r\"m -rf /",
            "\\rm -rf /",
            "'rm' -rf /",
            "rm -rf \"/\"",
            "rm -rf link/victim",
            "sh -c \"ssh box 'rm -rf /'\"",
            "bash -c 'cd / && rm -rf usr'",
            "sudo env X=1 sh -c 'rm -rf /'",
        ] {
            assert_eq!(decide(command), GuardAction::Deny, "{command}");
        }
        let deep = format!("{}rm -rf build", "eval ".repeat(8));
        assert!(
            decide(&deep) >= GuardAction::Ask,
            "decode depth overflow must not allow: {deep}"
        );
        assert_eq!(decide("git commit -m \"rm -rf /\""), GuardAction::Allow);
        assert_eq!(decide("rm -rf build"), GuardAction::Allow);
        assert_eq!(decide("eval rm -rf build"), GuardAction::Allow);
    }

    fn rule(id: &str, action: GuardAction, severity: Severity) -> GuardRule {
        GuardRule {
            id: id.into(),
            match_pattern: "*".into(),
            unless_pattern: None,
            tools: Vec::new(),
            cwd_prefix: None,
            shell_aware: true,
            primary_checkout_only: false,
            severity,
            action,
            say: "synthetic rule".into(),
            locked: false,
        }
    }

    #[test]
    fn corrupt_tampered_expired_or_overriding_snapshots_keep_the_baseline() {
        let resolve = |path: &Path| Some(path.to_path_buf());
        let cwd = Path::new("/repo");
        let context = CheckoutContext {
            cwd,
            primary_checkout: Some(cwd),
            resolve_path: &resolve,
        };
        let dir = tempfile::tempdir().expect("guard dir");

        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, b"{not json").expect("corrupt snapshot");
        let loaded = load_effective_rules(&corrupt, None, NOW_MS);
        assert_eq!(
            loaded.policy_degraded.as_deref(),
            Some("SNAPSHOT_PARSE_ERROR")
        );
        let decision = loaded.evaluate("rm -rf /", "shell", &context, |_| Some(false));
        assert_eq!(decision.action, GuardAction::Deny);
        assert_eq!(
            decision.policy_degraded.as_deref(),
            Some("SNAPSHOT_PARSE_ERROR")
        );

        let missing = load_effective_rules(&dir.path().join("missing.json"), None, NOW_MS);
        assert_eq!(
            missing
                .evaluate("rm -rf /", "shell", &context, |_| Some(false))
                .action,
            GuardAction::Deny
        );

        let tampered = dir.path().join("tampered.json");
        GuardRuleSnapshot::new(
            1,
            None::<u64>,
            vec![rule("custom.block", GuardAction::Deny, Severity::Block)],
        )
        .expect("snapshot")
        .write_atomic(&tampered)
        .expect("write snapshot");
        let bytes = std::fs::read_to_string(&tampered).expect("snapshot text");
        assert!(
            bytes.contains("\"action\":\"deny\""),
            "fixture shape: {bytes}"
        );
        std::fs::write(
            &tampered,
            bytes.replace("\"action\":\"deny\"", "\"action\":\"allow\""),
        )
        .expect("tamper");
        let loaded = load_effective_rules(&tampered, None, NOW_MS);
        assert_eq!(
            loaded.policy_degraded.as_deref(),
            Some("SNAPSHOT_HASH_MISMATCH")
        );
        assert_eq!(
            loaded
                .evaluate("rm -rf /", "shell", &context, |_| Some(false))
                .action,
            GuardAction::Deny
        );

        let expired = dir.path().join("expired.json");
        GuardRuleSnapshot::new(2, Some(NOW_MS - 1), Vec::new())
            .expect("snapshot")
            .write_atomic(&expired)
            .expect("write");
        assert_eq!(
            load_effective_rules(&expired, None, NOW_MS)
                .policy_degraded
                .as_deref(),
            Some("SNAPSHOT_EXPIRED")
        );

        let overriding = dir.path().join("override.json");
        GuardRuleSnapshot::new(
            3,
            None::<u64>,
            vec![rule(
                "baseline.rm_scope",
                GuardAction::Allow,
                Severity::Allow,
            )],
        )
        .expect("snapshot")
        .write_atomic(&overriding)
        .expect("write");
        let loaded = load_effective_rules(&overriding, None, NOW_MS);
        assert_eq!(
            loaded.policy_degraded, None,
            "positive control: the snapshot itself is valid"
        );
        assert_eq!(loaded.revision, Some(3));
        assert_eq!(
            loaded
                .evaluate("rm -rf /", "shell", &context, |_| Some(false))
                .action,
            GuardAction::Deny,
            "a snapshot cannot unlock a locked baseline rule"
        );
    }
}

#[test]
fn spend_guard_refuses_account_switch_outside_chain_and_enforces_model_pins() {
    use ferryx_hub::spend_guard::{
        authorize_account_switch, check_lane_pin, Refusal, DEFAULT_SUMMARY_DAILY_CAP_MICROUSD,
    };
    const PROVIDER: &str = "tm-security-provider";
    assert_eq!(
        DEFAULT_SUMMARY_DAILY_CAP_MICROUSD, 1_000_000,
        "the summary cap is $1/day"
    );
    assert_eq!(
        authorize_account_switch(PROVIDER, "backup", &[], false),
        Err(Refusal::AccountSwitch)
    );
    assert_eq!(
        authorize_account_switch(PROVIDER, "", &["".into()], false),
        Err(Refusal::AccountSwitch)
    );
    assert_eq!(
        authorize_account_switch(PROVIDER, "backup", &["primary".into()], false),
        Err(Refusal::AccountSwitch)
    );
    assert_eq!(
        authorize_account_switch(
            PROVIDER,
            "backup",
            &["primary".into(), "backup".into()],
            false
        ),
        Ok(())
    );

    const OPUS: &str = "mahoquot/claude-opus-5-5";
    const SMALL: &str = "mahoquot/gpt-6-luna";
    assert!(check_lane_pin("owner_dm", Some(OPUS), Some(OPUS)).is_ok());
    let drift =
        check_lane_pin("owner_dm", Some(OPUS), Some(SMALL)).expect_err("owner DM pin holds");
    assert_eq!(
        (
            drift.lane.as_str(),
            drift.expected.as_str(),
            drift.actual.as_str()
        ),
        ("owner_dm", OPUS, SMALL)
    );
    assert!(
        check_lane_pin("owner_dm", Some(OPUS), None).is_err(),
        "an unreported model is refused"
    );
    assert!(check_lane_pin("small", Some(SMALL), Some(OPUS)).is_err());
}

struct ExactLedger(String);

impl ApprovalLedger for ExactLedger {
    fn approves(&self, approval_receipt_id: &str, confirmation_digest: &str) -> bool {
        approval_receipt_id == "receipt-1" && confirmation_digest == self.0
    }
}

fn confirmation(action: WriteAction, repo_id: &str) -> WriteConfirmation {
    let pr_number = (action == WriteAction::PrMergeSquash).then_some(7);
    let head = "a".repeat(40);
    let digest = confirmation_digest(
        action,
        repo_id,
        "ferryx/tm/feature",
        "main",
        &head,
        "req-1",
        pr_number,
    );
    WriteConfirmation {
        repo_id: repo_id.into(),
        head_branch: "ferryx/tm/feature".into(),
        base_branch: "main".into(),
        expected_head_sha: head,
        action,
        request_id: "req-1".into(),
        pr_number,
        confirmation_digest: digest,
    }
}

#[test]
fn hub_autonomy_can_never_create_merge_or_land() {
    let repo_id = write_repo_id("ws-1", "feature");
    let code = |result: Result<(), IpcError>| result.err().map(|error| error.code);
    for action in [
        WriteAction::PrCreate,
        WriteAction::PrMergeSquash,
        WriteAction::Land,
    ] {
        let confirmed = confirmation(action, &repo_id);
        let exact = ExactLedger(confirmed.confirmation_digest.clone());
        let ledger: &dyn ApprovalLedger = &exact;
        assert_eq!(
            code(authorize_write(
                &CallerOrigin::HubAutonomous,
                Some(ledger),
                &confirmed,
                action,
                &repo_id
            )),
            Some(IpcErrorCode::Custom(AUTONOMOUS_MERGE_FORBIDDEN.into())),
            "{action:?}"
        );
        assert_eq!(
            authorize_write(&CallerOrigin::Desktop, None, &confirmed, action, &repo_id),
            Ok(()),
            "{action:?} control"
        );
        let phone = CallerOrigin::PhoneE2e {
            approval_receipt_id: "receipt-1".into(),
        };
        assert_eq!(
            authorize_write(&phone, Some(ledger), &confirmed, action, &repo_id),
            Ok(())
        );
        assert_eq!(
            code(authorize_write(&phone, None, &confirmed, action, &repo_id)),
            Some(IpcErrorCode::Custom(APPROVAL_RECEIPT_INVALID.into()))
        );
        let mut forged = confirmed.clone();
        forged.expected_head_sha = "b".repeat(40);
        assert_eq!(
            code(authorize_write(
                &CallerOrigin::Desktop,
                None,
                &forged,
                action,
                &repo_id
            )),
            Some(IpcErrorCode::Custom(CONFIRMATION_DIGEST_MISMATCH.into()))
        );
    }

    let create = gh_pr_create_args(
        "owner/repo",
        "ferryx/tm/feature",
        "main",
        "Title",
        Path::new("/tmp/body.md"),
    );
    let merge = gh_pr_merge_squash_args("owner/repo", 7, &"a".repeat(40));
    for argv in [&create, &merge] {
        for forbidden in [
            "--force",
            "-f",
            "--admin",
            "--auto",
            "--delete-branch",
            "--force-with-lease",
        ] {
            assert!(
                !argv.iter().any(|arg| arg == forbidden),
                "{forbidden} in {argv:?}"
            );
        }
        assert!(
            argv.iter().any(|arg| arg == "github.com/owner/repo"),
            "the repository is pinned: {argv:?}"
        );
    }
    assert!(merge
        .windows(2)
        .any(|pair| pair[0] == "--match-head-commit" && pair[1] == "a".repeat(40)));
    assert!(merge.iter().any(|arg| arg == "--squash"));
}

const CLIPBOARD_MARKERS: [&str; 4] = ["\x1b]52;", "\x1b]1337;Copy", "\x1b]5522;", "\x1b[?5522h"];

#[test]
fn replay_strips_every_chunk_split_clipboard_sequence() {
    let canary_b64 = STANDARD.encode(CANARY);
    let (head, tail) = canary_b64.split_at(canary_b64.len() / 2);
    let chunks: Vec<String> = vec![
        "visible-before\r\n".into(),
        "\x1b]52;c;".into(),
        head.into(),
        tail.into(),
        "\x07".into(),
        "\x1b]52;c;?\x1b\\".into(),
        "\x1b]52;c;!\x07".into(),
        "\x1b]1337;CopyToClipboard=c\x07".into(),
        "copied-text\r\n".into(),
        "\x1b]1337;EndCopy\x07".into(),
        format!("\x1b]5522;type=write;{canary_b64}\x1b\\"),
        "\x1b]5522;type=read\x07".into(),
        "\x1b[?5522h".into(),
        "visible-after\r\n".into(),
    ];
    let mut history = RetainedHistory::new(RetentionBudget::from_text_capacity(64 * 1024));
    for (sequence, chunk) in chunks.iter().enumerate() {
        history.push(sequence as u64 + 1, chunk.as_bytes());
    }
    let replay = history.replay();
    let text = String::from_utf8_lossy(&replay);
    assert_no_canary("retained-history replay", &replay);
    for marker in CLIPBOARD_MARKERS {
        assert!(
            !text.contains(marker),
            "replay re-arms {marker:?}: {text:?}"
        );
    }
    assert!(
        text.contains("visible-before") && text.contains("visible-after"),
        "positive control: {text:?}"
    );

    let mut joined = chunks.concat().into_bytes();
    assert!(!query_spans(&joined).is_empty());
    strip_replay_queries(&mut joined);
    let cleaned = String::from_utf8_lossy(&joined);
    assert_no_canary("stripped bytes", &joined);
    for marker in CLIPBOARD_MARKERS {
        assert!(!cleaned.contains(marker), "strip kept {marker:?}");
    }
    assert!(
        cleaned.contains("visible-before")
            && cleaned.contains("copied-text")
            && cleaned.contains("visible-after")
    );

    let mut title = b"\x1b]0;tm-title\x07".to_vec();
    strip_replay_queries(&mut title);
    assert_eq!(title, b"\x1b]0;tm-title\x07");
}
