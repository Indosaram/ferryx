//! Credential lifecycle must synchronously drop the direct route of the replaced
//! generation, and a stale (already superseded) failure must leave the new route.
use super::*;
use crate::paired_host::direct_route::DirectGuard;
use axum::{routing::get, Json};
use serde_json::json;

struct Fixture {
    root: tempfile::TempDir,
    service: PairedHostService,
    origin: String,
    relay: crate::paired_host::test_e2e_relay::MockE2eRelay,
}

impl Fixture {
    async fn start() -> Self {
        let root = tempfile::tempdir().unwrap();
        let gateway = axum::Router::new().route(
            "/api/v1/capabilities",
            get(|| async move {
                Json(json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"macos","accessScope":"machine","permission":"control","capabilities":[],"limits":{"directoryEntries":10,"terminalSessions":10}}))
            }),
        );
        let exchange: crate::paired_host::test_e2e_relay::ExchangeHook = std::sync::Arc::new(
            |input| {
                (
                    input["pin"].as_str().unwrap().to_owned(),
                    "a".to_owned(),
                    json!({"id":"fixture", "name":"fixture", "permission":"control", "accessScope":"machine", "createdAt":1, "lastSeenAt":1}),
                )
            },
        );
        let relay = crate::paired_host::test_e2e_relay::MockE2eRelay::spawn_with_exchange(
            "a", exchange, gateway,
        )
        .await;
        let origin = relay.origin.clone();
        let service = PairedHostService::open_test_loopback(root.path().join("data"));
        Self {
            root,
            service,
            origin,
            relay,
        }
    }

    async fn pair(&self, pin: &str) -> HostView {
        self.service
            .pair(PairRequest {
                relay_origin: self.origin.clone(),
                pin: Secret(pin.into()),
                display_label: "fixture".into(),
            })
            .await
            .unwrap()
    }

    async fn finish(self) {
        self.relay.shutdown().await;
        self.root.close().unwrap();
    }
}

/// Publishes a live direct route for `host` without any network (guard is inert).
fn plant_route(host: &str) {
    let epoch = GLOBAL_DIRECT_ROUTES
        .begin_attempt(host, std::time::Instant::now())
        .expect("no route or attempt is live for this host");
    assert!(GLOBAL_DIRECT_ROUTES.publish(
        host,
        epoch,
        "http://127.0.0.1:9".into(),
        DirectGuard::default()
    ));
    assert!(has_route(host));
}

fn has_route(host: &str) -> bool {
    GLOBAL_DIRECT_ROUTES.origin_for(host).is_some()
}

async fn bounded(test: impl std::future::Future<Output = ()>) {
    tokio::time::timeout(Duration::from_secs(10), test)
        .await
        .expect("lifecycle test exceeded its bound");
}

#[tokio::test]
async fn re_pair_drops_superseded_direct_route() {
    bounded(async {
        let fixture = Fixture::start().await;
        let first = fixture.pair("first").await;
        plant_route(&first.host_id);
        let second = fixture.pair("second").await;
        assert_eq!(second.generation.0, first.generation.0 + 1);
        assert!(!has_route(&second.host_id));
        fixture.finish().await;
    })
    .await;
}

#[tokio::test]
async fn revoke_on_auth_failure_drops_direct_route() {
    bounded(async {
        let fixture = Fixture::start().await;
        let host = fixture.pair("first").await;
        plant_route(&host.host_id);
        fixture
            .service
            .revoke_confirmed_auth_failure(host.host_id.clone(), host.generation, "UNAUTHORIZED")
            .await;
        assert!(!has_route(&host.host_id));
        fixture.finish().await;
    })
    .await;
}

#[tokio::test]
async fn forget_drops_direct_route() {
    bounded(async {
        let fixture = Fixture::start().await;
        let host = fixture.pair("first").await;
        plant_route(&host.host_id);
        fixture
            .service
            .forget(host.host_id.clone(), host.generation)
            .await
            .unwrap();
        assert!(!has_route(&host.host_id));
        fixture.finish().await;
    })
    .await;
}

#[tokio::test]
async fn stale_generation_failure_keeps_fresh_direct_route() {
    bounded(async {
        let fixture = Fixture::start().await;
        let old = fixture.pair("old").await;
        let fresh = fixture.pair("fresh").await;
        let host = fresh.host_id.clone();
        plant_route(&host);
        fixture
            .service
            .revoke_confirmed_auth_failure(host.clone(), old.generation, "UNAUTHORIZED")
            .await;
        assert!(fixture
            .service
            .forget(host.clone(), old.generation)
            .await
            .is_err());
        assert!(has_route(&host));
        stop_direct(&GLOBAL_DIRECT_ROUTES, &host, fresh.generation.0);
        assert!(!has_route(&host));
        fixture.finish().await;
    })
    .await;
}

#[tokio::test]
async fn pair_exposes_authenticated_exchange_device_id_on_host_view() {
    bounded(async {
        let fixture = Fixture::start().await;
        let host = fixture.pair("pair-device-id").await;
        assert_eq!(
            host.device_id.as_deref(),
            Some("fixture"),
            "authenticated exchange device id is preserved on HostView"
        );
        let list = fixture.service.list().await.unwrap();
        assert_eq!(
            list[0].device_id.as_deref(),
            Some("fixture"),
            "device identity is retained in persistent inventory"
        );
        fixture.finish().await;
    })
    .await;
}

#[tokio::test]
async fn adopted_ssh_link_persists_and_publishes_one_update() {
    bounded(async {
        let mut fixture = Fixture::start().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        fixture.service.set_event_sink(Arc::new(move |event| {
            let _ = tx.send(event);
        }));
        let host = fixture.pair("ssh-link").await;
        while rx.try_recv().is_ok() {}

        fixture
            .service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, "ssh-box".into())
            .await
            .unwrap();
        let update = rx.try_recv().expect("a new link publishes an update");
        assert_eq!(update.r#type, "update");
        assert_eq!(update.host.unwrap().ssh_host_id.as_deref(), Some("ssh-box"));
        assert_eq!(
            fixture.service.list().await.unwrap()[0]
                .ssh_host_id
                .as_deref(),
            Some("ssh-box")
        );

        fixture
            .service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, "ssh-box".into())
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "an unchanged link publishes nothing"
        );

        let stale = Epoch(host.generation.0 + 1);
        assert!(fixture
            .service
            .adopt_verified_ssh_link(host.host_id.clone(), stale, "ssh-other".into())
            .await
            .is_err());
        fixture.finish().await;
    })
    .await;
}
