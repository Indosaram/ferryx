use super::{
    account_reconcile::AccountMachine,
    inventory::{GrantScope, Inventory, Pairing},
    platform_view::{HostPlatformView, PlatformBook, PAIRED_HOST_PLATFORM_CAPABILITY},
    service::PairedHostService,
};
use crate::{remote::machine_protocol::Platform, scoped_contracts::Epoch};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

fn entry(generation: u64, platform: Platform, updated_at_ms: u64) -> HostPlatformView {
    HostPlatformView {
        host_id: "host".into(),
        generation: Epoch(generation),
        platform,
        updated_at_ms,
    }
}

#[test]
fn book_fences_stale_generations_and_preserves_probe_over_seed() {
    let mut book = PlatformBook::default();
    let seed = entry(2, Platform::Linux, 1);
    assert!(book.seed_if_absent(seed.clone()));
    assert!(!book.seed_if_absent(entry(2, Platform::Windows, 2)));
    assert!(!book.record_probe(entry(1, Platform::Windows, 3)));
    assert!(!book.seed_if_absent(entry(1, Platform::Windows, 3)));
    assert_eq!(book.get("host", Epoch(2)), Some(&seed));
    let probe = entry(2, Platform::Macos, 4);
    assert!(book.record_probe(probe.clone()));
    assert!(!book.record_probe(probe.clone()));
    assert!(!book.seed_if_absent(entry(2, Platform::Linux, 5)));
    assert_eq!(book.get("host", Epoch(2)), Some(&probe));
    assert!(
        book.record_probe(entry(2, Platform::Macos, 6)),
        "timestamp refresh is stored"
    );
    assert!(
        !book.record_probe(entry(2, Platform::Windows, 5)),
        "older same-generation timestamp is rejected"
    );
    assert_eq!(
        book.get("host", Epoch(2)).unwrap().platform,
        Platform::Macos
    );
    assert!(book.seed_if_absent(entry(3, Platform::Windows, 7)));
    assert!(book.get("host", Epoch(2)).is_none());
    assert!(book.record_probe(entry(4, Platform::Linux, 8)));
    book.remove("host");
    assert!(book.get("host", Epoch(4)).is_none());
}

#[test]
fn wire_shape_and_malformed_platform_input() {
    let value =
        serde_json::json!({"hostId":"host","generation":"2","platform":"macos","updatedAtMs":8});
    assert_eq!(
        serde_json::to_value(entry(2, Platform::Macos, 8)).unwrap(),
        value
    );
    assert_eq!(
        serde_json::from_value::<HostPlatformView>(value.clone()).unwrap(),
        entry(2, Platform::Macos, 8)
    );
    let mut malformed = value;
    malformed["platform"] = serde_json::json!("darwin");
    assert!(serde_json::from_value::<HostPlatformView>(malformed).is_err());
    for (name, expected) in [
        ("macos", Some(Platform::Macos)),
        ("darwin", Some(Platform::Macos)),
        ("linux", Some(Platform::Linux)),
        ("windows", Some(Platform::Windows)),
        ("unknown", None),
        ("", None),
    ] {
        let machine: AccountMachine =
            serde_json::from_value(serde_json::json!({"machineId":"a","platform":name})).unwrap();
        assert_eq!(machine.parsed_platform(), expected);
    }
    let absent: AccountMachine =
        serde_json::from_value(serde_json::json!({"machineId":"a"})).unwrap();
    assert_eq!(absent.parsed_platform(), None);
    assert!(serde_json::from_value::<AccountMachine>(
        serde_json::json!({"machineId":"a","platform":42})
    )
    .is_err());
}

async fn seeded() -> (
    tempfile::TempDir,
    PairedHostService,
    super::inventory::HostView,
) {
    let (root, host) = ferryx_foundation::blocking::run_blocking(|| {
        let root = tempfile::tempdir().unwrap();
        let host = Inventory::open(root.path())
            .unwrap()
            .pair(&Pairing {
                relay_origin: "https://relay.example".into(),
                machine_id: "a".into(),
                display_label: "A".into(),
                grant_scope: GrantScope::Machine,
                device_token: "private-fixture-token".into(),
            })
            .unwrap();
        Ok((root, host))
    })
    .await
    .unwrap();
    let service = PairedHostService::open(root.path().to_owned());
    (root, service, host)
}

#[tokio::test]
async fn restart_already_usable_seeds_absent_platform_without_overwriting_probe() {
    let (_root, service, host) = seeded().await;
    let machine: AccountMachine = serde_json::from_value(serde_json::json!({
        "machineId":"a", "enrollmentEpoch":7, "platform":"darwin"
    }))
    .unwrap();
    let paired = BTreeMap::from([("a".into(), "7".into())]);
    assert!(service.platform_list().await.unwrap().is_empty());
    assert!(
        service
            .account_machine_already_usable(&machine, &paired)
            .await
    );
    assert_eq!(
        service.platform_list().await.unwrap()[0].platform,
        Platform::Macos
    );
    service
        .record_platform(host.host_id.clone(), host.generation, Platform::Linux)
        .await;
    assert!(
        service
            .account_machine_already_usable(&machine, &paired)
            .await
    );
    assert_eq!(
        service.platform_list().await.unwrap()[0].platform,
        Platform::Linux
    );
    assert!(
        !service
            .account_machine_already_usable(&machine, &BTreeMap::new())
            .await
    );
}

#[tokio::test]
async fn list_ignores_platform_from_another_generation() {
    let (_root, service, host) = seeded().await;
    let mut stale = entry(host.generation.0 + 1, Platform::Windows, 1);
    stale.host_id = host.host_id.clone();
    assert!(service.platform.lock().unwrap().record_probe(stale));
    assert!(service.platform_list().await.unwrap().is_empty());
}

#[tokio::test]
async fn sink_deduplicates_and_stale_forgotten_and_revoked_observations_are_rejected() {
    for revoke in [false, true] {
        let (_root, service, host) = seeded().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        service.set_platform_sink(Arc::new(move |entry| {
            tx.send(entry).unwrap();
        }));
        assert!(
            service
                .seed_platform_if_absent(host.host_id.clone(), host.generation, Platform::Linux)
                .await
        );
        assert_eq!(rx.try_recv().unwrap().platform, Platform::Linux);
        service
            .record_platform(host.host_id.clone(), host.generation, Platform::Linux)
            .await;
        assert!(rx.try_recv().is_err());
        assert!(
            !service
                .seed_platform_if_absent(host.host_id.clone(), host.generation, Platform::Windows)
                .await
        );
        assert!(
            service
                .record_platform(host.host_id.clone(), host.generation, Platform::Macos)
                .await
        );
        assert_eq!(rx.try_recv().unwrap().platform, Platform::Macos);
        assert!(
            !service
                .record_platform(
                    host.host_id.clone(),
                    Epoch(host.generation.0 + 1),
                    Platform::Windows
                )
                .await
        );
        assert!(rx.try_recv().is_err());
        if revoke {
            service
                .revoke_confirmed_auth_failure(
                    host.host_id.clone(),
                    host.generation,
                    "UNAUTHORIZED",
                )
                .await;
        } else {
            service
                .forget(host.host_id.clone(), host.generation)
                .await
                .unwrap();
        }
        assert!(service.platform_list().await.unwrap().is_empty());
        assert!(
            !service
                .record_platform(host.host_id.clone(), host.generation, Platform::Windows)
                .await
        );
        assert!(service
            .platform
            .lock()
            .unwrap()
            .get(&host.host_id, host.generation)
            .is_none());
        assert!(rx.try_recv().is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_capability_gates_platform_list() {
    for supported in [false, true] {
        let mut caps = vec!["pairedHostInventoryV1"];
        if supported {
            caps.push(PAIRED_HOST_PLATFORM_CAPABILITY);
        }
        let (_root, client, task) = super::client::probe_tests::fake_daemon(caps).await;
        let view = tokio::time::timeout(
            Duration::from_secs(10),
            crate::ipc::paired_host::platform_list_view(&client),
        )
        .await
        .unwrap()
        .unwrap();
        task.abort();
        assert_eq!(view.supported, supported);
        assert_eq!(view.entries.len(), usize::from(supported));
        if supported {
            assert_eq!(view.entries[0].platform, Platform::Linux);
        }
    }
}
