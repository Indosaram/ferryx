//! Account-attested direct (P2P) peer records (re-exported from `ferryx-remote-core`) plus
//! test fixtures and route integration tests for the peer-record endpoint.

pub use ferryx_remote_core::peer_record::*;

/// Test-only account service and identities shared by the route, client and host tests.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::sync::Arc;

    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use ed25519_dalek::SigningKey;
    use ferryx_remote_core::auth::MachineIdentity;

    use crate::store::{AccountStore, MachineRecord, UserRecord};

    pub fn identity(machine_id: &str, seed: u8) -> MachineIdentity {
        let key = SigningKey::from_bytes(&[seed; 32]);
        MachineIdentity {
            machine_id: machine_id.to_string(),
            display_name: machine_id.to_string(),
            public_key: STANDARD.encode(key.verifying_key().to_bytes()),
            private_key: STANDARD.encode(key.to_bytes()),
        }
    }

    pub struct AccountFixture {
        pub origin: String,
        pub account_public_key: String,
        pub signing_key: Arc<SigningKey>,
        server: tokio::task::JoinHandle<()>,
        _tmp: tempfile::TempDir,
    }

    impl Drop for AccountFixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// A real account router on loopback, seeded with `(owner user id, machine id, public key)`.
    pub async fn spawn_account(machines: &[(&str, &str, &str)]) -> AccountFixture {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = AccountStore::load(tmp.path()).unwrap();
        for (index, (owner, machine_id, public_key)) in machines.iter().enumerate() {
            store
                .users
                .entry(owner.to_string())
                .or_insert_with(|| UserRecord {
                    user_id: owner.to_string(),
                    email: format!("{owner}@test.local"),
                    created_at: 1,
                });
            store.machines.insert(
                format!("rec-{machine_id}"),
                MachineRecord {
                    machine_record_id: format!("rec-{machine_id}"),
                    owner_user_id: owner.to_string(),
                    machine_id: machine_id.to_string(),
                    display_name: machine_id.to_string(),
                    public_key: public_key.to_string(),
                    attach_public_key: String::new(),
                    relay_origin: "https://relay.test".to_string(),
                    platform: "test".to_string(),
                    enrollment_epoch: 1 + index as u64,
                    enrolled_at: 1,
                    last_seen_at: 0,
                    device_key: None,
                },
            );
        }
        store.save(tmp.path()).unwrap();
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(
            tmp.path().join("mail"),
        ));
        let state = Arc::new(crate::service::AccountState::new(
            tmp.path(),
            "https://relay.test",
            mailer,
        ));
        let signing_key = state.signing_key().unwrap();
        let account_public_key = state.account_public_key();
        let router = crate::service::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        AccountFixture {
            origin: format!("http://{addr}"),
            account_public_key,
            signing_key,
            server,
            _tmp: tmp,
        }
    }

    /// An "account" that answers every peer-record request with `record` (forgery fixtures).
    pub async fn spawn_record_stub(record: String) -> (String, tokio::task::JoinHandle<()>) {
        let router = axum::Router::new().route(
            "/api/account/v1/machines/{machine_id}/peer-record",
            axum::routing::get(move || {
                let record = record.clone();
                async move { axum::Json(serde_json::json!({ "record": record, "expiresAt": 0 })) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}"), handle)
    }

    pub fn http() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap()
    }
}

#[cfg(test)]
mod route_tests {
    use super::test_support::*;
    use super::*;
    use crate::store::now_secs;
    use std::time::Duration;

    const LIMIT: Duration = Duration::from_secs(10);

    async fn request(
        origin: &str,
        target: &str,
        caller: Option<(&ferryx_remote_core::auth::MachineIdentity, &str)>,
    ) -> (u16, serde_json::Value) {
        let mut builder = http().get(format!(
            "{origin}/api/account/v1/machines/{target}/peer-record"
        ));
        if let Some((identity, nonce_target)) = caller {
            let ts = now_secs();
            let nonce = peer_record_auth_nonce(&identity.machine_id, nonce_target);
            let sig = ferryx_remote_core::auth::sign_challenge(identity, &nonce, ts).unwrap();
            builder = builder
                .header(PEER_AUTH_MACHINE_HEADER, &identity.machine_id)
                .header(PEER_AUTH_TS_HEADER, ts.to_string())
                .header(PEER_AUTH_SIG_HEADER, sig);
        }
        let response = tokio::time::timeout(LIMIT, builder.send())
            .await
            .expect("bounded")
            .unwrap();
        let status = response.status().as_u16();
        (
            status,
            response.json().await.unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn peer_record_route_enforces_machine_auth_and_owner() {
        let (a, b, c) = (
            identity("mach-a", 21),
            identity("mach-b", 22),
            identity("mach-c", 23),
        );
        let fx = spawn_account(&[
            ("user-1", "mach-a", &a.public_key),
            ("user-1", "mach-b", &b.public_key),
            ("user-2", "mach-c", &c.public_key),
        ])
        .await;

        // 401: no machine auth at all.
        let (status, body) = request(&fx.origin, "mach-b", None).await;
        assert_eq!(status, 401, "{body}");
        assert_eq!(body["code"], "MACHINE_AUTH_REQUIRED");

        // 401: a signature by a key that is not the caller's enrolled key.
        let impostor = identity("mach-a", 99);
        let (status, body) = request(&fx.origin, "mach-b", Some((&impostor, "mach-b"))).await;
        assert_eq!(status, 401, "{body}");
        assert_eq!(body["code"], "MACHINE_SIGNATURE_INVALID");

        // 401: a valid signature bound to another target is not reusable.
        let (status, _) = request(&fx.origin, "mach-b", Some((&a, "mach-c"))).await;
        assert_eq!(status, 401);

        // 401: an unknown caller machine.
        let stranger = identity("mach-x", 24);
        let (status, _) = request(&fx.origin, "mach-b", Some((&stranger, "mach-b"))).await;
        assert_eq!(status, 401);

        // 403: cross-owner.
        let (status, body) = request(&fx.origin, "mach-c", Some((&a, "mach-c"))).await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["code"], "PEER_OWNER_MISMATCH");

        // 404: unknown target.
        let (status, _) = request(&fx.origin, "mach-zz", Some((&a, "mach-zz"))).await;
        assert_eq!(status, 404);

        // 200: same owner; the record verifies against the account key and carries b's key.
        let (status, body) = request(&fx.origin, "mach-b", Some((&a, "mach-b"))).await;
        assert_eq!(status, 200, "{body}");
        let record = body["record"].as_str().unwrap();
        let claims =
            verify_peer_record(&fx.account_public_key, "mach-b", record, now_secs()).unwrap();
        assert_eq!(claims.public_key, b.public_key);
        assert_eq!(claims.owner_key, "user-1");
        assert_eq!(claims.enrollment_epoch, 2);
        assert!(claims.expires_at <= now_secs() + PEER_RECORD_TTL_SECS);
        assert!(verify_peer_record(&fx.account_public_key, "mach-a", record, now_secs()).is_none());
    }
}
