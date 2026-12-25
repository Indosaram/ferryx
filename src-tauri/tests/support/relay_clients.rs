//! What the two-node suite plays: this build's phone and desktop, whose sessions carry numbers.
//!
//! A session's traffic is a port forward through the machine to [`Numbers`], which counts up from
//! 1 on every connection. A lost, repeated or reordered byte breaks the count, and so does a
//! session that ends.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use ferryx_lib::paired_host::client::{MachineClient, Operation, OperationRequest};
use ferryx_lib::paired_host::inventory::HostAttach;
use ferryx_lib::paired_host::relay_mux;
use ferryx_lib::paired_host::secure_http::{
    client_attach_dir, open_secure_websocket, SecureTarget,
};
use ferryx_lib::paired_host::service::{PairedHostService, RedeemGrantRequest, Secret};
use ferryx_lib::remote::attach_client::{
    attach_opaque_session, load_or_generate_client_attach_identity,
};
use ferryx_lib::remote::attach_identity::AttachIdentity;
use ferryx_lib::remote::auth::{AuthManager, DeviceAccessScope, DevicePermission};
use ferryx_lib::remote::relay_server::SessionKind;
use ferryx_lib::remote::session_transport::proxy_secure_to_gateway;
use futures_util::StreamExt as _;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest as _, protocol::WebSocketConfig, Message,
};
use tokio_tungstenite::WebSocketStream;

use crate::suite::{answer, http, WAIT};

/// Bounds one attempt of the desktop client, which bounds each of its own steps with 30 s.
const DESKTOP_DIAL: Duration = Duration::from_secs(70);

/// The data directory of this process: the desktop client in it keeps its key there. Emptied once,
/// before the first use.
pub static DATA: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(env!("CARGO_CRATE_NAME"));
    match std::fs::remove_dir_all(&dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            panic!("cannot empty {}: {error}", dir.display())
        }
        _ => std::fs::create_dir_all(dir.join("remote")).unwrap(),
    }
    std::env::set_var("FERRYX_DATA_DIR", &dir);
    std::env::set_var("FERRYX_ALLOW_INSECURE_RELAY", "1");
    ferryx_lib::install_crypto_provider();
    dir
});

/// What a client must know about a machine to encrypt to it.
#[derive(Clone)]
pub struct MachineKey {
    pub machine_id: String,
    pub attach_public_key: String,
    pub enrollment_epoch: String,
}

/// A machine's own gateway, where a device trades a grant of the machine's account for its token.
pub struct Gateway {
    pub origin: String,
    pub auth: Arc<AuthManager>,
}

impl Gateway {
    /// A single-use grant for the device with `key`, as the machine gets it from its account.
    /// Without a key it takes the one of the device that redeems it.
    pub fn grant(&self, key: Option<&AttachIdentity>) -> String {
        let grant = uuid::Uuid::new_v4().to_string();
        self.auth
            .register_account_machine_capability(
                &grant,
                DevicePermission::Control,
                DeviceAccessScope::Machine,
                key.map(|key| key.public_key.clone()),
                None,
            )
            .unwrap();
        grant
    }
}

/// A paired device.
pub struct Phone {
    pub machine: MachineKey,
    pub key: AttachIdentity,
    pub token: String,
    /// Its id at the machine.
    pub device_id: String,
}

impl Phone {
    /// Redeems a grant of the machine at its gateway.
    pub async fn pair(
        gateway: &Gateway,
        name: &str,
        key: AttachIdentity,
        machine: &MachineKey,
    ) -> Result<Self, String> {
        let grant = gateway.grant(Some(&key));
        let body = json!({ "code": grant, "deviceName": name, "attachPublicKey": key.public_key });
        let request = http()
            .post(format!("{}/api/v1/pair/exchange", gateway.origin))
            .json(&body);
        let answer = answer(request).await?;
        let token = answer["token"].as_str().ok_or("no token in the answer")?;
        let device_id = answer["device"]["id"].as_str().ok_or("no device id")?;
        Ok(Self {
            machine: machine.clone(),
            key,
            token: token.into(),
            device_id: device_id.into(),
        })
    }

    /// Encrypts an open tunnel to the machine and reads numbers from `port` through it.
    pub async fn count<S>(
        &self,
        tunnel: WebSocketStream<S>,
        session_id: &str,
        port: u16,
    ) -> Result<Live, String>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let machine = &self.machine;
        let secure = attach_opaque_session(
            tunnel,
            &self.key,
            &machine.attach_public_key,
            &machine.machine_id,
            session_id,
            &machine.enrollment_epoch,
        )
        .await
        .map_err(|error| format!("the machine did not answer the handshake: {error}"))?;
        let (near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(proxy_secure_to_gateway(secure, far));
        let mut request = format!("ws://localhost{}", numbers_path(port))
            .into_client_request()
            .unwrap();
        let bearer = format!("Bearer {}", self.token).parse().unwrap();
        request.headers_mut().insert("authorization", bearer);
        let (socket, _) = tokio_tungstenite::client_async(request, near)
            .await
            .map_err(|error| format!("the machine refused the port forward: {error}"))?;
        Ok(Live::read(socket))
    }
}

/// The machine's port forward to a [`Numbers`] server.
fn numbers_path(port: u16) -> String {
    format!("/api/v1/tunnel/tcp?host=127.0.0.1&port={port}")
}

/// This build's desktop client. It learns the machine's home from the canonical relay and picks the
/// relay of every dial itself.
pub struct Desktop {
    http: reqwest::Client,
    host_id: String,
    generation: u64,
    relay: String,
    machine_id: String,
    attach: HostAttach,
    token: String,
}

impl Desktop {
    /// Pairs the desktop of the account session `login` with the machine and keeps its host list in
    /// `dir`.
    pub async fn pair(
        dir: &Path,
        relay: &str,
        login: &str,
        gateway: &Gateway,
        machine: &MachineKey,
    ) -> Result<Self, String> {
        LazyLock::force(&DATA);
        std::fs::create_dir_all(dir).unwrap();
        let service = PairedHostService::open(dir.into());
        let key = client_attach_dir()
            .map_err(|error| error.code)
            .and_then(|dir| load_or_generate_client_attach_identity(&dir))?;
        let request = RedeemGrantRequest {
            relay_origin: relay.into(),
            machine_id: machine.machine_id.clone(),
            display_label: "suite".into(),
            pairing_token: Secret(gateway.grant(Some(&key))),
            machine_attach_public_key: machine.attach_public_key.clone(),
            enrollment_epoch: machine.enrollment_epoch.clone(),
            account_session_token: Secret(login.into()),
        };
        let paired = timeout(DESKTOP_DIAL, service.redeem_grant(request)).await;
        let host = paired
            .map_err(|_| format!("no pairing within {DESKTOP_DIAL:?}"))?
            .map_err(|error| format!("{}: {}", error.code, error.message))?;
        // The first request goes to the canonical relay, whose answer names the machine's home.
        let capabilities = OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation: Operation::Capabilities,
        };
        let client = MachineClient::new();
        timeout(DESKTOP_DIAL, client.execute(&service, capabilities))
            .await
            .map_err(|_| format!("no capabilities within {DESKTOP_DIAL:?}"))?
            .map_err(|error| format!("capabilities: {}", error.code))?;
        // That connection stays at the canonical relay. The next one goes to the home.
        relay_mux::evict_host(&host.host_id);
        // This test cannot read the token of that host, so it pairs the same key once more.
        let phone = Phone::pair(gateway, "desktop", key, machine).await?;
        Ok(Self {
            http: http(),
            host_id: host.host_id,
            generation: host.generation.0,
            relay: relay.into(),
            machine_id: phone.machine.machine_id,
            attach: HostAttach {
                machine_attach_public_key: phone.machine.attach_public_key,
                enrollment_epoch: phone.machine.enrollment_epoch,
            },
            token: phone.token,
        })
    }

    pub async fn open(&self, port: u16) -> Result<Live, String> {
        let target = SecureTarget {
            http: &self.http,
            host_id: &self.host_id,
            generation: self.generation,
            relay_origin: &self.relay,
            machine_id: &self.machine_id,
            display_label: "suite",
            ssh_host_id: None,
            attach: &self.attach,
            bearer: &self.token,
            published_origins: &[],
            session_kind: SessionKind::Http,
        };
        let path = numbers_path(port);
        let dial = open_secure_websocket(&target, &path, WebSocketConfig::default());
        match timeout(DESKTOP_DIAL, dial).await {
            Ok(Ok(socket)) => Ok(Live::read(socket)),
            Ok(Err(error)) => Err(error.code),
            Err(_) => Err(format!("no session within {DESKTOP_DIAL:?}")),
        }
    }
}

/// Writes 1, 2, 3 and so on to every connection, one line every 20 ms.
pub struct Numbers {
    pub port: u16,
    _server: JoinSet<()>,
}

impl Numbers {
    pub async fn serve() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut server = JoinSet::new();
        server.spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((mut tcp, _)) = listener.accept().await {
                connections.spawn(async move {
                    let mut pace = tokio::time::interval(Duration::from_millis(20));
                    for number in 1_u64.. {
                        pace.tick().await;
                        if tcp
                            .write_all(format!("{number}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        Self {
            port,
            _server: server,
        }
    }
}

/// An open session that carries numbers. It closes when dropped.
pub struct Live {
    last: watch::Receiver<u64>,
    reader: JoinSet<String>,
}

impl Live {
    fn read<S>(mut socket: WebSocketStream<S>) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (progress, last) = watch::channel(0);
        let mut reader = JoinSet::new();
        reader.spawn(async move {
            let mut unread = Vec::<u8>::new();
            let mut last = 0_u64;
            loop {
                match socket.next().await {
                    Some(Ok(Message::Binary(bytes))) => unread.extend_from_slice(&bytes),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(_)) | None => return format!("it closed after number {last}"),
                    Some(Err(error)) => return format!("it broke after number {last}: {error}"),
                }
                while let Some(end) = unread.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = unread.drain(..=end).collect();
                    let line = String::from_utf8_lossy(&line);
                    if line.trim() != (last + 1).to_string() {
                        return format!("{:?} came after number {last}", line.trim());
                    }
                    last += 1;
                    progress.send_replace(last);
                }
            }
        });
        Self { last, reader }
    }

    /// Waits for `count` numbers from now on and returns the last one, or says why they stopped.
    pub async fn advance(&mut self, count: u64) -> Result<u64, String> {
        let from = *self.last.borrow();
        let more = self.last.wait_for(|last| *last >= from + count);
        let more = timeout(WAIT, more).await.map(|last| last.map(|last| *last));
        match more {
            Ok(Ok(last)) => Ok(last),
            Ok(Err(_)) => Err(self.end().await),
            Err(_) => Err(format!(
                "{} of {count} numbers came within {WAIT:?} after number {from}",
                *self.last.borrow() - from
            )),
        }
    }

    /// Waits until the session has ended and says how.
    pub async fn end(&mut self) -> String {
        match self.reader.join_next().await {
            Some(Ok(reason)) => reason,
            other => format!("its reader ended: {other:?}"),
        }
    }
}
