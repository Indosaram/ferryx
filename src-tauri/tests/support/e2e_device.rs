//! A paired client of the real relay for integration tests.
//!
//! The relay serves no plaintext `/host/*` route, so a test reaches a machine the way a paired
//! device does: it redeems an account grant with its own attach key, then every TCP connection made
//! to [`Tunnel::addr`] is carried to the machine in its own end-to-end encrypted relay session.

use std::{net::SocketAddr, sync::Arc};

use ferryx_lib::paired_host::attach::attach_relay_session;
use ferryx_lib::remote::attach_client::load_or_generate_client_attach_identity;
use ferryx_lib::remote::auth::{AuthManager, DeviceAccessScope, DevicePermission};
use ferryx_lib::remote::relay_client::RelayClient;
use ferryx_lib::remote::session_transport::proxy_secure_to_gateway;
use serde_json::{json, Value};

#[derive(Clone)]
pub struct PairedDevice {
    pub token: String,
    relay: String,
    machine_id: String,
    machine_attach_key: String,
    enrollment_epoch: String,
    client: reqwest::Client,
    identity: Arc<tempfile::TempDir>,
}

/// A loopback listener whose connections reach the paired machine only through the relay.
pub struct Tunnel {
    pub addr: SocketAddr,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl PairedDevice {
    /// Pairs at machine scope the way an account does: the machine holds a single-use grant and
    /// its gateway trades it for a token bound to this device's attach key. Waits until the
    /// machine's control channel at `relay` is live.
    pub async fn pair(
        client: reqwest::Client,
        relay: &str,
        gateway: &str,
        machine: &RelayClient,
        machine_id: &str,
        auth: &AuthManager,
        name: &str,
    ) -> Self {
        machine
            .subscribe_lease_capability()
            .wait_for(Option::is_some)
            .await
            .unwrap();
        let grant = uuid::Uuid::new_v4().to_string();
        let (identity, public_key) = tokio::task::spawn_blocking(|| {
            let dir = tempfile::tempdir().unwrap();
            let key = load_or_generate_client_attach_identity(dir.path())
                .unwrap()
                .public_key;
            (dir, key)
        })
        .await
        .unwrap();
        auth.register_account_machine_capability(
            &grant,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            Some(public_key.clone()),
            None,
        )
        .unwrap();
        let response = client
            .post(format!("{gateway}/api/v1/pair/exchange"))
            .header("content-type", "application/json")
            .body(
                json!({"code": grant, "deviceName": name, "attachPublicKey": public_key})
                    .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let exchange: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        Self {
            token: exchange["token"].as_str().unwrap().to_owned(),
            relay: relay.to_owned(),
            machine_id: machine_id.to_owned(),
            machine_attach_key: exchange["machineAttachPublicKey"]
                .as_str()
                .unwrap()
                .to_owned(),
            enrollment_epoch: exchange["enrollmentEpoch"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            client,
            identity: Arc::new(identity),
        }
    }

    /// Asks the relay for an end-to-end session to `machine_id` with this device's token.
    pub async fn allocate(&self, machine_id: &str) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}/api/v1/attach/session?e2e=1", self.relay))
            .bearer_auth(&self.token)
            .header("content-type", "application/json")
            .body(json!({"machineId": machine_id}).to_string())
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        (status, body)
    }

    pub async fn tunnel(&self) -> Tunnel {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let device = self.clone();
        let accept = tokio::spawn(async move {
            loop {
                let (local, _) = listener.accept().await.unwrap();
                let device = device.clone();
                tokio::spawn(async move { device.carry(local).await });
            }
        });
        Tunnel { addr, accept }
    }

    async fn carry(&self, local: tokio::net::TcpStream) {
        let (status, session) = self.allocate(&self.machine_id).await;
        assert_eq!(
            status, 200,
            "relay refused an end-to-end session: {session}"
        );
        let secure = attach_relay_session(
            &self.relay,
            session["sessionId"].as_str().unwrap(),
            &self.machine_id,
            &self.machine_attach_key,
            &self.enrollment_epoch,
            self.identity.path(),
        )
        .await
        .unwrap();
        // A test may drop either end mid-request, so the way a splice ends is not asserted here.
        if let Err(error) = proxy_secure_to_gateway(secure, local).await {
            eprintln!("end-to-end tunnel ended: {error}");
        }
    }
}
