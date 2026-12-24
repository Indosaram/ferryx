//! A control relay with its embedded account service, one signed-in owner and the daemon side of
//! one machine, for the home route contract tests.

use super::*;
use crate::account::mailer::FileMailer;
use crate::account::origin::DeploymentMode;
use crate::account::service::AccountState;
use crate::account::store::{token_hash, MachineRecord, SessionRecord, UserRecord};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

pub(super) const WAIT: Duration = Duration::from_secs(20);
const SESSION: &str = "session-1";

pub(super) struct World {
    pub(super) relay: RelayState,
    pub(super) account: Arc<AccountState>,
    /// The canonical origin: `http://127.0.0.1:<port>`.
    pub(super) origin: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Drop for World {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn attach_key(seed: u8) -> String {
    let secret = x25519_dalek::StaticSecret::from([seed; 32]);
    STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes())
}

/// The next text frame, exactly as sent.
pub(super) async fn next_text(socket: &mut TestSocket) -> String {
    loop {
        let frame = timeout(WAIT, socket.next()).await.unwrap();
        match frame.unwrap().unwrap() {
            TMessage::Ping(_) | TMessage::Pong(_) => {}
            TMessage::Text(text) => return text.to_string(),
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

pub(super) async fn send_text(socket: &mut TestSocket, text: String) {
    socket.send(TMessage::Text(text.into())).await.unwrap();
}

/// Returns once the relay has handled everything sent before, and proves that it sent no text
/// frame meanwhile.
pub(super) async fn quiet_barrier(socket: &mut TestSocket) {
    let mark = uuid::Uuid::new_v4().to_string();
    let ping = TMessage::Ping(mark.clone().into_bytes().into());
    socket.send(ping).await.unwrap();
    loop {
        let frame = timeout(WAIT, socket.next()).await.unwrap();
        match frame.unwrap().unwrap() {
            TMessage::Pong(payload) if payload.as_ref() == mark.as_bytes() => return,
            TMessage::Ping(_) | TMessage::Pong(_) => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

/// Opens a control channel to the relay at `origin`; a data node also gets `route_epoch`.
pub(super) async fn connect_at(
    origin: &str,
    machine_id: &str,
    seed: u8,
    capabilities: &str,
    route_epoch: Option<u64>,
) -> (TestSocket, String) {
    let url = format!("{}/tunnel/control", origin.replace("http", "ws"));
    let mut request = url.into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert(DAEMON_CAPABILITIES_HEADER, capabilities.parse().unwrap());
    if let Some(route_epoch) = route_epoch {
        headers.insert(ROUTE_EPOCH_HEADER, route_epoch.into());
    }
    let mut socket = tokio_tungstenite::connect_async(request).await.unwrap().0;
    let raw = next_text(&mut socket).await;
    let challenge: ControlChallenge = serde_json::from_str(&raw).unwrap();
    let identity = identity(seed, machine_id);
    let auth = ControlAuth {
        enrollment_token: None,
        machine_id: machine_id.into(),
        display_name: machine_id.into(),
        public_key: identity.public_key.clone(),
        signature: crate::remote::auth::sign_control_challenge(
            &identity,
            challenge.audience.as_deref().unwrap(),
            &challenge.nonce,
            challenge.timestamp,
        )
        .unwrap(),
        timestamp: challenge.timestamp,
        device_key: None,
    };
    send_text(&mut socket, serde_json::to_string(&auth).unwrap()).await;
    let answer: ControlAuthResponse = serde_json::from_str(&next_text(&mut socket).await).unwrap();
    assert!(answer.success, "{answer:?}");
    // The channel is registered and its opening work done once it answers.
    quiet_barrier(&mut socket).await;
    (socket, raw)
}

impl World {
    pub(super) async fn start() -> Self {
        Self::start_in(DeploymentMode::SelfHost).await
    }

    pub(super) async fn start_in(mode: DeploymentMode) -> Self {
        crate::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let mailer = Arc::new(FileMailer::with_dir(dir.path().join("mail")));
        let account = Arc::new(
            AccountState::new(dir.path().join("account"), &origin, mailer)
                .with_relay_origin(&origin)
                .with_deployment_mode(mode),
        );
        let relay =
            RelayState::new_with_key_store(vec![], dir.path().join("machine_keys.json")).unwrap();
        let router = relay_router_with_account(
            relay.clone(),
            Some(account.account_public_key()),
            Some(account.clone()),
        );
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let world = Self {
            relay,
            account,
            origin,
            client: reqwest::Client::new(),
            server,
            _dir: dir,
        };
        world
            .account
            .mutate(|store| {
                store.users.insert(
                    "u1".into(),
                    UserRecord {
                        user_id: "u1".into(),
                        email: "u1@example.com".into(),
                        created_at: 1,
                    },
                );
                store.sessions.insert(
                    token_hash(SESSION),
                    SessionRecord {
                        user_id: "u1".into(),
                        expires_at: current_time_secs() + 3600,
                    },
                );
                Ok(())
            })
            .unwrap();
        world.enroll("m1", 1);
        world
    }

    pub(super) fn enroll(&self, machine_id: &str, seed: u8) {
        let record = MachineRecord {
            machine_record_id: format!("rec-{machine_id}"),
            owner_user_id: "u1".into(),
            machine_id: machine_id.into(),
            display_name: machine_id.into(),
            public_key: identity(seed, machine_id).public_key,
            attach_public_key: attach_key(seed),
            relay_origin: self.origin.clone(),
            platform: "linux".into(),
            enrollment_epoch: 1,
            enrolled_at: 1,
            last_seen_at: 1,
            device_key: None,
        };
        self.account
            .mutate(|store| {
                store
                    .machines
                    .insert(record.machine_record_id.clone(), record);
                Ok(())
            })
            .unwrap();
    }

    /// Opens a key-authenticated control channel and returns it with the raw challenge.
    pub(super) async fn connect(
        &self,
        machine_id: &str,
        seed: u8,
        capabilities: &str,
    ) -> (TestSocket, String) {
        connect_at(&self.origin, machine_id, seed, capabilities, None).await
    }

    /// An attach allocation by the owner's account session.
    pub(super) fn attach_request(&self) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/api/v1/attach/session", self.origin))
            .bearer_auth(SESSION)
            .json(&json!({ "machineId": "m1" }))
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> String {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.origin))
            .bearer_auth(SESSION);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = timeout(WAIT, request.send()).await.unwrap().unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        text
    }

    pub(super) async fn list(&self) -> String {
        self.call(Method::GET, "/api/account/v1/machines", None)
            .await
    }

    pub(super) async fn attach(&self, control: &mut TestSocket) -> String {
        let answer = self
            .call(
                Method::POST,
                "/api/v1/attach/session",
                Some(json!({ "machineId": "m1" })),
            )
            .await;
        let notice: IncomingSessionNotice =
            serde_json::from_str(&next_text(control).await).unwrap();
        assert!(notice.opaque);
        answer
    }

    pub(super) async fn grant(&self, control: &mut TestSocket) -> String {
        let request = json!({
            "machineRecordId": "rec-m1", "enrollmentEpoch": "1", "deviceLabel": "phone",
            "installationId": "installation-1", "grantScope": "machine",
            "attachPublicKey": attach_key(9),
        });
        let daemon = async {
            let delivery: AccountGrantOfferDelivery =
                serde_json::from_str(&next_text(control).await).unwrap();
            assert_eq!(delivery.machine_id, "m1");
            let ack = AccountGrantOfferDelivered {
                grant_id: None,
                status: "ready".into(),
            };
            send_text(control, serde_json::to_string(&ack).unwrap()).await;
        };
        let path = "/api/account/v1/machines/rec-m1/grants";
        tokio::join!(self.call(Method::POST, path, Some(request)), daemon).0
    }

    pub(super) async fn exchange(&self, control: &mut TestSocket) -> String {
        let registration = RegisterPairingPin {
            generation: None,
            pin: "123456".into(),
            pairing_token: "pairing-secret-one".into(),
            machine_id: "m1".into(),
            expires_at: current_time_secs() + 60,
        };
        send_text(control, serde_json::to_string(&registration).unwrap()).await;
        let ack: RegisterPairingPinAck = serde_json::from_str(&next_text(control).await).unwrap();
        assert_eq!(ack.status, "ready");
        let daemon = async {
            let notice: IncomingSessionNotice =
                serde_json::from_str(&next_text(control).await).unwrap();
            let base = self.origin.replace("http", "ws");
            let url = format!("{base}/tunnel/data/{}", notice.session_id);
            let mut data = tokio_tungstenite::connect_async(url).await.unwrap().0;
            let request = timeout(WAIT, data.next()).await.unwrap().unwrap().unwrap();
            assert!(request
                .into_data()
                .starts_with(b"POST /api/v1/pair/exchange HTTP/1.1\r\n"));
            let body =
                r#"{"token":"device-token","device":{"id":"d1","name":"phone"},"machineId":"m1"}"#;
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            data.send(TMessage::Binary(answer.into_bytes().into()))
                .await
                .unwrap();
            data.close(None).await.unwrap();
        };
        let request = json!({ "pin": "123456", "deviceName": "phone" });
        tokio::join!(
            self.call(Method::POST, "/api/v1/pair/exchange", Some(request)),
            daemon
        )
        .0
    }

    /// Every answer the contract extends and the control challenge, for a machine on `node-0`
    /// behind a daemon as released. Values that differ in every run become `<field>`; every
    /// other byte is as sent.
    pub(super) async fn unrouted_answers(&self) -> String {
        let (mut control, challenge) = self
            .connect(
                "m1",
                1,
                crate::remote::protocol::DAEMON_WS_BRIDGE_CAPABILITIES,
            )
            .await;
        let answers = [
            ("controlChallenge", challenge),
            ("machines", self.list().await),
            ("grant", self.grant(&mut control).await),
            ("pairExchange", self.exchange(&mut control).await),
            ("attachSession", self.attach(&mut control).await),
        ];
        answers
            .into_iter()
            .map(|(name, answer)| format!("{name} {}\n", self.without_run_values(answer)))
            .collect()
    }

    fn without_run_values(&self, answer: String) -> String {
        const PER_RUN: [&str; 9] = [
            "nonce",
            "timestamp",
            "lastSeenAt",
            "sessionId",
            "grantId",
            "pairingToken",
            "expiresAt",
            "sealed",
            "issuedAt",
        ];
        fn mask(answer: &mut String, value: &Value) {
            match value {
                Value::Array(items) => items.iter().for_each(|item| mask(answer, item)),
                Value::Object(fields) => {
                    for (name, value) in fields {
                        if PER_RUN.contains(&name.as_str()) {
                            let sent = format!("\"{name}\":{value}");
                            assert!(answer.contains(&sent), "{sent}");
                            *answer = answer.replace(&sent, &format!("\"{name}\":<{name}>"));
                        } else {
                            mask(answer, value);
                        }
                    }
                }
                _ => {}
            }
        }
        let value: Value = serde_json::from_str(&answer).unwrap();
        let mut masked = answer;
        mask(&mut masked, &value);
        masked.replace(&self.origin, "<origin>")
    }
}
