//! Router-level tests for the device-key enroll tier: a reinstall of the same device takes back
//! its own offline record, and nothing else is ever merged (plan machine-identity-dedup, todo 2).

use std::sync::Arc;

use serde_json::Value;

use super::onboarding_tests::{
    enroll_with_device_key, get, seed_machine, seed_user, send, spawn, Fixture, ORIGIN,
};
use super::origin::DeploymentMode;
use super::peer_record::test_support::identity;
use super::service::backfill_enrolled_machine_device_key;
use super::store::{now_secs, EnrollmentCodeRecord, MachineRecord, SupervisorLeaseRecord};

fn device_key(digit: char) -> String {
    digit.to_string().repeat(64)
}

fn seed_code(fx: &Fixture, user_id: &str, code: &str) {
    let (user_id, hash) = (
        user_id.to_string(),
        crate::remote::auth::enrollment_code_hash(code),
    );
    fx.state
        .mutate(|store| {
            store.enrollment_codes.insert(
                hash,
                EnrollmentCodeRecord {
                    user_id,
                    account_origin: ORIGIN.to_string(),
                    expires_at: now_secs() + 3600,
                    ..Default::default()
                },
            );
            Ok(())
        })
        .unwrap();
}

fn seed_keyed_machine(fx: &Fixture, owner: &str, machine_id: &str, key: &str, last_seen_at: u64) {
    let record = MachineRecord {
        machine_record_id: format!("rec-{machine_id}"),
        owner_user_id: owner.to_string(),
        machine_id: machine_id.to_string(),
        display_name: machine_id.to_string(),
        public_key: format!("pk-{machine_id}"),
        attach_public_key: format!("apk-{machine_id}"),
        relay_origin: ORIGIN.to_string(),
        platform: "linux".to_string(),
        enrollment_epoch: 1,
        enrolled_at: 10,
        last_seen_at,
        device_key: Some(key.to_string()),
    };
    fx.state
        .mutate(|store| {
            store
                .machines
                .insert(record.machine_record_id.clone(), record);
            Ok(())
        })
        .unwrap();
}

/// Installs a relay-style liveness probe under which only `live` machine ids are connected.
fn probe_live(fx: &Fixture, live: &'static [&'static str]) {
    let live: std::collections::HashSet<&'static str> = live.iter().copied().collect();
    let probe = move |machine_id: &str| live.contains(machine_id);
    fx.state.set_liveness_probe(Some(Arc::new(probe)));
}

fn machines_of(fx: &Fixture, owner: &str) -> Vec<MachineRecord> {
    fx.state
        .load()
        .unwrap()
        .machines
        .into_values()
        .filter(|machine| machine.owner_user_id == owner)
        .collect()
}

fn record(fx: &Fixture, record_id: &str) -> MachineRecord {
    fx.state.load().unwrap().machines[record_id].clone()
}

fn record_id(body: &Value) -> &str {
    body["machineRecordId"].as_str().expect("machineRecordId")
}

#[tokio::test]
async fn same_device_reinstall_takes_over_its_offline_record() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    let token = seed_user(&fx, "user-a", "a@test.local");
    let key = device_key('a');
    seed_keyed_machine(&fx, "user-a", "old-install", &key, 100);
    probe_live(&fx, &[]);
    seed_code(&fx, "user-a", "code-1");

    let reinstall = identity("new-install", 11);
    let (status, body) = enroll_with_device_key(&fx, &reinstall, "code-1", Some(&key)).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(record_id(&body), "rec-old-install");
    assert_eq!(body["enrollmentEpoch"], "2");
    assert_eq!(machines_of(&fx, "user-a").len(), 1, "no record is added");
    let taken = record(&fx, "rec-old-install");
    assert_eq!(taken.machine_id, "new-install");
    assert_eq!(taken.public_key, reinstall.public_key);
    assert_eq!(taken.device_key.as_deref(), Some(key.as_str()));
    let (status, listed) = get(&fx, "/api/account/v1/machines", &token).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed[0]["deviceKey"], key.as_str());
}

#[tokio::test]
async fn live_record_of_the_same_device_is_never_taken_over() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    let key = device_key('b');
    seed_keyed_machine(&fx, "user-a", "old-install", &key, 100);
    probe_live(&fx, &["old-install"]);
    seed_code(&fx, "user-a", "code-1");

    let clone = identity("cloned-vm", 12);
    let (status, body) = enroll_with_device_key(&fx, &clone, "code-1", Some(&key)).await;

    assert_eq!(status, 200, "{body}");
    assert_ne!(record_id(&body), "rec-old-install");
    assert_eq!(body["enrollmentEpoch"], "1");
    assert_eq!(machines_of(&fx, "user-a").len(), 2);
    assert_eq!(record(&fx, "rec-old-install").machine_id, "old-install");
    assert_eq!(
        record(&fx, record_id(&body)).device_key.as_deref(),
        Some(key.as_str()),
        "the new record keeps the key it enrolled with"
    );
}

#[tokio::test]
async fn another_owner_with_the_same_device_key_gets_its_own_record() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    seed_user(&fx, "user-b", "b@test.local");
    let key = device_key('c');
    seed_keyed_machine(&fx, "user-a", "a-install", &key, 100);
    probe_live(&fx, &[]);
    seed_code(&fx, "user-b", "code-b");

    let (status, body) =
        enroll_with_device_key(&fx, &identity("b-install", 13), "code-b", Some(&key)).await;

    assert_eq!(status, 200, "{body}");
    assert_ne!(record_id(&body), "rec-a-install");
    assert_eq!(record(&fx, record_id(&body)).owner_user_id, "user-b");
    assert_eq!(record(&fx, "rec-a-install").machine_id, "a-install");
}

#[tokio::test]
async fn keyless_enroll_never_takes_over_a_keyed_record() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    seed_keyed_machine(&fx, "user-a", "old-install", &device_key('d'), 100);
    probe_live(&fx, &[]);
    seed_code(&fx, "user-a", "code-1");

    let (status, body) =
        enroll_with_device_key(&fx, &identity("older-client", 14), "code-1", None).await;

    assert_eq!(status, 200, "{body}");
    assert_ne!(record_id(&body), "rec-old-install");
    assert_eq!(record(&fx, record_id(&body)).device_key, None);
    assert_eq!(machines_of(&fx, "user-a").len(), 2);
}

#[tokio::test]
async fn malformed_device_key_is_ignored() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    let key = device_key('e');
    seed_keyed_machine(&fx, "user-a", "old-install", &key, 100);
    probe_live(&fx, &[]);
    let malformed = [
        key.to_uppercase(),
        key[..63].to_string(),
        format!("{key}e"),
        "g".repeat(64),
        String::new(),
    ];
    for (index, bad) in malformed.iter().enumerate() {
        let code = format!("code-{index}");
        seed_code(&fx, "user-a", &code);
        let machine = identity(&format!("bad-key-{index}"), 20 + index as u8);

        let (status, body) = enroll_with_device_key(&fx, &machine, &code, Some(bad)).await;

        assert_eq!(status, 200, "{bad:?}: {body}");
        assert_ne!(record_id(&body), "rec-old-install", "{bad:?} took over");
        assert_eq!(
            record(&fx, record_id(&body)).device_key,
            None,
            "{bad:?} must not be stored"
        );
    }
    assert_eq!(record(&fx, "rec-old-install").machine_id, "old-install");
}

#[tokio::test]
async fn fresh_last_seen_does_not_block_takeover_when_the_probe_says_offline() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    let key = device_key('f');
    seed_keyed_machine(&fx, "user-a", "old-install", &key, now_secs());
    probe_live(&fx, &[]);
    seed_code(&fx, "user-a", "code-1");

    let (status, body) =
        enroll_with_device_key(&fx, &identity("new-install", 15), "code-1", Some(&key)).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(record_id(&body), "rec-old-install");
}

#[tokio::test]
async fn one_live_record_of_the_device_blocks_takeover_of_an_offline_one() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    let key = device_key('1');
    seed_keyed_machine(&fx, "user-a", "live-install", &key, 100);
    seed_keyed_machine(&fx, "user-a", "gone-install", &key, 200);
    probe_live(&fx, &["live-install"]);
    seed_code(&fx, "user-a", "code-1");

    let (status, body) =
        enroll_with_device_key(&fx, &identity("third-install", 16), "code-1", Some(&key)).await;

    assert_eq!(status, 200, "{body}");
    assert_ne!(record_id(&body), "rec-gone-install");
    assert_ne!(record_id(&body), "rec-live-install");
    let gone = record(&fx, "rec-gone-install");
    assert_eq!(gone.machine_id, "gone-install");
    assert_eq!(gone.enrollment_epoch, 1);
    assert_eq!(machines_of(&fx, "user-a").len(), 3);
}

#[tokio::test]
async fn takeover_at_the_plan_machine_limit_succeeds() {
    use crate::account::billing::entitlement::FREE_HOSTS;
    let fx = spawn(DeploymentMode::Commercial).await;
    seed_user(&fx, "user-a", "a@test.local");
    let key = device_key('2');
    seed_keyed_machine(&fx, "user-a", "old-install", &key, 100);
    for index in 1..FREE_HOSTS {
        let filler = identity(&format!("filler-{index}"), 100 + index as u8);
        seed_machine(&fx, "user-a", &filler.machine_id, &filler.public_key);
    }
    probe_live(&fx, &[]);
    seed_code(&fx, "user-a", "code-full");
    seed_code(&fx, "user-a", "code-reinstall");

    let (status, refused) = enroll_with_device_key(
        &fx,
        &identity("another-device", 30),
        "code-full",
        Some(&device_key('3')),
    )
    .await;
    assert_eq!(status, 402, "the plan is full: {refused}");
    assert_eq!(refused["code"], "PLAN_LIMIT_REACHED");

    let (status, body) = enroll_with_device_key(
        &fx,
        &identity("new-install", 31),
        "code-reinstall",
        Some(&key),
    )
    .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(record_id(&body), "rec-old-install");
    assert_eq!(machines_of(&fx, "user-a").len(), FREE_HOSTS as usize);
}

#[tokio::test]
async fn takeover_releases_the_old_installs_supervisor_lease() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    let key = device_key('4');
    seed_keyed_machine(&fx, "user-a", "old-install", &key, 100);
    let far = now_secs() + 3600;
    fx.state
        .mutate(|store| {
            let held = |supervisor_id: &str| SupervisorLeaseRecord {
                user_id: "user-a".into(),
                supervisor_id: supervisor_id.into(),
                holder_machine_id: "old-install".into(),
                fence: 7,
                expires_at: far,
                checkpoint_id: None,
                checkpoint_at: None,
                released: false,
                reserved_for: None,
                reserved_fence: None,
                updated_at: 1,
            };
            store.supervisor_leases.insert(
                "user-a".into(),
                ["default", "work"]
                    .into_iter()
                    .map(|bot| (bot.to_string(), held(bot)))
                    .collect(),
            );
            Ok(())
        })
        .unwrap();
    probe_live(&fx, &[]);
    seed_code(&fx, "user-a", "code-1");

    let (status, body) =
        enroll_with_device_key(&fx, &identity("new-install", 17), "code-1", Some(&key)).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(record_id(&body), "rec-old-install");
    let leases = fx.state.load().unwrap().supervisor_leases["user-a"].clone();
    assert_eq!(leases.len(), 2, "one row per bot");
    for (bot, lease) in leases {
        assert!(lease.released, "the old install's {bot} lease is released");
        assert!(lease.expires_at < far, "and no longer blocks a sibling");
        assert_eq!(
            lease.holder_machine_id, "old-install",
            "the new install never inherits a lease it did not take"
        );
        assert_eq!(lease.fence, 7);
    }
}

#[tokio::test]
async fn keyless_reenroll_keeps_the_stored_device_key() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    let key = device_key('5');
    let machine = identity("same-install", 18);
    seed_keyed_machine(&fx, "user-a", &machine.machine_id, &key, 100);
    seed_code(&fx, "user-a", "code-1");

    let (status, body) = enroll_with_device_key(&fx, &machine, "code-1", None).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(record_id(&body), "rec-same-install");
    assert_eq!(body["enrollmentEpoch"], "2");
    assert_eq!(
        record(&fx, "rec-same-install").device_key.as_deref(),
        Some(key.as_str())
    );
}

#[tokio::test]
async fn without_a_liveness_probe_a_device_key_never_takes_over() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    let key = device_key('6');
    seed_keyed_machine(&fx, "user-a", "old-install", &key, 0);
    seed_code(&fx, "user-a", "code-1");

    let (status, body) =
        enroll_with_device_key(&fx, &identity("new-install", 19), "code-1", Some(&key)).await;

    assert_eq!(status, 200, "{body}");
    assert_ne!(record_id(&body), "rec-old-install");
    assert_eq!(machines_of(&fx, "user-a").len(), 2);
    assert_eq!(
        record(&fx, record_id(&body)).device_key.as_deref(),
        Some(key.as_str()),
        "the key is still stored for a later takeover where liveness is known"
    );
}

#[tokio::test]
async fn backfill_sets_null_device_key() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    seed_machine(&fx, "user-a", "legacy-install", "pk-legacy");
    assert_eq!(record(&fx, "rec-legacy-install").device_key, None);

    let key = device_key('7');
    let changed = backfill_enrolled_machine_device_key(
        &fx.state,
        "legacy-install",
        "user-a",
        "pk-legacy",
        &key,
    )
    .expect("backfill");

    assert!(changed);
    assert_eq!(
        record(&fx, "rec-legacy-install").device_key.as_deref(),
        Some(key.as_str())
    );
}

#[tokio::test]
async fn backfill_does_not_overwrite_existing_device_key() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    let existing = device_key('8');
    seed_keyed_machine(&fx, "user-a", "keyed-install", &existing, 100);

    let changed = backfill_enrolled_machine_device_key(
        &fx.state,
        "keyed-install",
        "user-a",
        "pk-keyed-install",
        &device_key('9'),
    )
    .expect("backfill");

    assert!(!changed);
    assert_eq!(
        record(&fx, "rec-keyed-install").device_key.as_deref(),
        Some(existing.as_str())
    );
}

#[tokio::test]
async fn backfill_ignores_malformed_device_key() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    seed_user(&fx, "user-a", "a@test.local");
    seed_machine(&fx, "user-a", "legacy-install", "pk-legacy");
    let valid = device_key('a');
    let malformed = [
        valid.to_uppercase(),
        valid[..63].to_string(),
        format!("{valid}a"),
        "g".repeat(64),
        String::new(),
    ];

    for bad in &malformed {
        let changed = backfill_enrolled_machine_device_key(
            &fx.state,
            "legacy-install",
            "user-a",
            "pk-legacy",
            bad,
        )
        .expect("malformed key is ignored cleanly");
        assert!(!changed, "{bad:?} must not modify the row");
    }
    assert_eq!(record(&fx, "rec-legacy-install").device_key, None);
}

#[tokio::test]
async fn backfill_does_not_touch_revoked_record() {
    let fx = spawn(DeploymentMode::SelfHost).await;
    let token = seed_user(&fx, "user-a", "a@test.local");
    seed_machine(&fx, "user-a", "revoked-install", "pk-revoked");

    let (status, _) = send(
        &fx,
        reqwest::Method::POST,
        "/api/account/v1/machines/rec-revoked-install/revoke",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 204);

    let changed = backfill_enrolled_machine_device_key(
        &fx.state,
        "revoked-install",
        "user-a",
        "pk-revoked",
        &device_key('b'),
    )
    .expect("backfill on revoked record is a no-op");

    assert!(!changed);
    assert!(machines_of(&fx, "user-a").is_empty());
}
