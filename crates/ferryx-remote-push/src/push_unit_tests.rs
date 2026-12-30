//! Pure unit tests for the push subscription store, preferences, payload scrubbing,
//! deep links, and sealed envelope wire vectors.

use super::*;
use crate::apns::{ApnsEnvironment, ApnsSubscription};

#[test]
fn deep_links_open_the_card_and_name_no_terminal_content() {
    assert_eq!(
        ferryx_hub_proto::supervisor::push_policy::decision_deep_link("mac:s1"),
        "/?panel=decision&session=mac%3As1"
    );
    let one = decision_notification(&["mac:s1".to_string()], "Claude Code", Some("feature-x"));
    assert_eq!(one.state, "decision");
    assert_eq!(one.body, "Claude Code in feature-x");
    assert_eq!(
        one.url.as_deref(),
        Some("/?panel=decision&session=mac%3As1")
    );
    let many = decision_notification(&["mac:s1".to_string(), "win:s2".to_string()], "", None);
    assert_eq!(many.url.as_deref(), Some("/?panel=decision"));
    assert_eq!(many.agent_id, "");
}

#[test]
fn preferences_update_only_the_callers_subscriptions() {
    let store = PushStore::new();
    let token = |digit: &str| digit.repeat(64);
    store
        .subscribe_apns("d1", &token("a"), ApnsEnvironment::Sandbox, true)
        .unwrap();
    store
        .subscribe_apns("d2", &token("b"), ApnsEnvironment::Sandbox, true)
        .unwrap();
    let prefs = PushPreferences {
        phone_needs_input: Some(false),
        phone_finished_mode: Some(FinishedMode::EveryTurn),
        ..Default::default()
    };
    assert_eq!(store.set_preferences("d1", &prefs).unwrap(), 1);
    let d1 = &store.apns_for_device("d1")[0];
    assert!(!d1.needs_input);
    assert_eq!(d1.finished_mode, FinishedMode::EveryTurn);
    let d2 = &store.apns_for_device("d2")[0];
    assert!(d2.needs_input);
    assert_eq!(d2.finished_mode, FinishedMode::LongTurns);
    let body: PushApnsSubscribeRequest =
        serde_json::from_value(serde_json::json!({ "token": token("c") })).unwrap();
    assert!(body.phone_needs_input);
    assert!(!body.sandbox);
}

/// A push store written while browser Web Push existed still loads: its APNs rows and mutes are
/// kept, and the retired `subscriptions` list is dropped at the next write.
#[test]
fn a_store_file_with_retired_browser_subscriptions_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let token = "ab".repeat(32);
    std::fs::write(
        &path,
        serde_json::json!({
            "subscriptions": [{
                "deviceId": "d1",
                "endpoint": "https://fcm.googleapis.com/fcm/send/a",
                "keys": { "p256dh": "k", "auth": "a" },
                "needsInput": true,
                "finishedMode": "longTurns"
            }],
            "apns": [{ "deviceId": "d1", "token": token }],
            "muted_sessions": ["mac:s1"]
        })
        .to_string(),
    )
    .unwrap();

    let store = PushStore::load(Some(path.clone()));
    assert_eq!(store.list_apns()[0].token, token);
    assert!(store.is_session_muted("mac:s1"));

    store.set_session_muted("mac:s2", true).unwrap();
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(written.get("subscriptions").is_none());
    assert_eq!(written["apns"][0]["token"], token.as_str());
}

/// Persistence and ownership rules of the store: an APNs row round-trips through the file, one
/// token cannot be adopted or removed by another device, and a gone token is dropped from disk.
#[test]
fn apns_subscriptions_persist_and_keep_one_owner_per_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let store = PushStore::load(Some(path.clone()));
    let token = "ab".repeat(32);

    store
        .subscribe_apns("d1", &token, ApnsEnvironment::Sandbox, true)
        .unwrap();

    assert_eq!(store.list_apns().len(), 1);
    let reloaded = PushStore::load(Some(path.clone()));
    assert_eq!(
        reloaded.list_apns()[0].environment,
        ApnsEnvironment::Sandbox
    );
    assert_eq!(reloaded.list_apns()[0].token, token);

    // Re-subscribing the same token must replace the stored environment rather than duplicate
    // it: a phone that moved to a distribution build has to start receiving production pushes.
    store
        .subscribe_apns("d1", &token, ApnsEnvironment::Production, false)
        .unwrap();
    let stored = store.list_apns();
    assert_eq!(stored.len(), 1, "one row per token");
    assert_eq!(stored[0].environment, ApnsEnvironment::Production);
    assert!(!stored[0].needs_input, "the latest preference wins");

    // Another device may not adopt a token it does not own, and its removal must not succeed.
    assert!(store
        .subscribe_apns("d2", &token, ApnsEnvironment::Production, true)
        .is_err());
    assert!(store.unsubscribe_apns("d2", &token).is_err());
    assert_eq!(store.list_apns().len(), 1);

    // A gone token is dropped, and the drop survives a reload.
    store.remove_gone_apns(&token).unwrap();
    assert!(store.list_apns().is_empty());
    assert!(PushStore::load(Some(path)).list_apns().is_empty());
}

fn registration(
    needs_input: bool,
    finished_mode: FinishedMode,
    error_enabled: bool,
) -> ApnsSubscription {
    ApnsSubscription {
        device_id: "d".into(),
        token: "a".repeat(64),
        environment: ApnsEnvironment::Sandbox,
        needs_input,
        finished_mode,
        error_enabled,
        loudness: LoudnessOverrides::default(),
    }
}

#[test]
fn finished_pushes_follow_the_finished_mode_and_errors_default_on() {
    assert_eq!(
        FinishedMode::default(),
        FinishedMode::LongTurns,
        "the default never changes"
    );
    let long = Some(LONG_TURN.as_millis() as u64);
    let short = Some(LONG_TURN.as_millis() as u64 - 1);
    let off = registration(true, FinishedMode::Off, true);
    for turn in [None, short, long] {
        assert!(
            !PushKind::Finished.wanted_by_apns(&off, turn),
            "Off emits no finished push"
        );
    }
    let long_turns = registration(true, FinishedMode::LongTurns, true);
    assert!(
        !PushKind::Finished.wanted_by_apns(&long_turns, short),
        "a short turn is not long"
    );
    assert!(
        !PushKind::Finished.wanted_by_apns(&long_turns, None),
        "an unmeasured turn is not long"
    );
    assert!(PushKind::Finished.wanted_by_apns(&long_turns, long));
    let every = registration(false, FinishedMode::EveryTurn, true);
    assert!(
        PushKind::Finished.wanted_by_apns(&every, short)
            && PushKind::Finished.wanted_by_apns(&every, None)
    );
    assert!(
        !PushKind::Decision.wanted_by_apns(&every, None),
        "needs-input still gates decisions"
    );
    assert!(PushKind::Error.wanted_by_apns(&every, None));
    assert!(
        !PushKind::Error.wanted_by_apns(&registration(true, FinishedMode::EveryTurn, false), None)
    );
    // An older stored registration has no error switch: errors are on.
    let old: ApnsSubscription = serde_json::from_value(serde_json::json!({
        "deviceId": "d", "token": "a", "needsInput": true, "finishedMode": "longTurns"
    }))
    .unwrap();
    assert!(old.error_enabled);
    assert_eq!(old.loudness, LoudnessOverrides::default());
}

#[test]
fn loudness_preferences_change_loudness_only_and_survive_a_resubscribe() {
    let store = PushStore::new();
    let token = "a".repeat(64);
    let subscribe = || {
        store
            .subscribe_apns("d1", &token, ApnsEnvironment::Sandbox, true)
            .unwrap()
    };
    subscribe();
    let prefs = PushPreferences {
        phone_error_enabled: Some(false),
        phone_loudness: Some(
            LoudnessOverrides {
                finished: Some(AlertLoudness::Active),
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    };
    assert_eq!(store.set_preferences("d1", &prefs).unwrap(), 1);
    subscribe();
    let sub = &store.apns_for_device("d1")[0];
    assert!(!sub.error_enabled);
    assert_eq!(
        sub.loudness.resolve(PushKind::Finished),
        AlertLoudness::Active
    );
    assert_eq!(
        sub.loudness.resolve(PushKind::Decision),
        AlertLoudness::TimeSensitive
    );
    // The alert keeps its severity: the state a client badges does not follow loudness.
    let notification =
        attention_notification(PushKind::Finished, &["mac:s1".to_string()], "Claude", None);
    assert_eq!(notification.state, "finished");
    assert_eq!(notification.loudness(&sub.loudness), AlertLoudness::Active);
}

#[test]
fn finished_and_error_alerts_open_the_session_row_by_its_canonical_link() {
    let one = attention_notification(
        PushKind::Error,
        &["mac:s1".to_string()],
        "Claude Code",
        Some("feature-x"),
    );
    assert_eq!(one.state, "error");
    assert_eq!(one.body, "Claude Code in feature-x");
    assert_eq!(one.url.as_deref(), Some("/?panel=session&session=mac%3As1"));
    let many = attention_notification(
        PushKind::Finished,
        &["mac:s1".to_string(), "win:s2".to_string()],
        "",
        None,
    );
    assert_eq!(many.url.as_deref(), Some("/?panel=session"));
    assert_eq!(many.body, "2 sessions finished");
    assert_eq!(many.agent_id, "");
}

#[test]
fn the_payload_allowlist_strips_paths_secrets_pins_and_hidden_characters() {
    let raw = AgentStateNotification {
        agent_id: "mac:s1\u{202e}".into(),
        agent_name: "Claude\u{0007} Code".into(),
        worktree: Some("/Users/someone/private/repo".into()),
        state: "error".into(),
        title: "Failed with Bearer abc.def.ghi".into(),
        body: "see https://user:pw@example.com/x?token=s3cret#frag code 123456\u{2028}next".into(),
        url: Some("https://evil.example/".into()),
    };
    let public = raw.public();
    assert_eq!(public.agent_id, "mac:s1");
    assert_eq!(public.agent_name, "Claude Code");
    assert!(
        !public.worktree.as_deref().unwrap_or("").contains("/Users/"),
        "{:?}",
        public.worktree
    );
    assert!(!public.title.contains("abc.def.ghi"), "{}", public.title);
    for secret in [
        "user", "pw@", "token=", "s3cret", "frag", "123456", "\u{2028}",
    ] {
        assert!(!public.body.contains(secret), "{secret} in {}", public.body);
    }
    assert!(public.body.contains("https://example.com/x"));
    assert_eq!(public.url, None, "only our own panel links are tap targets");
    let long = scrub_push_text(&"x".repeat(500));
    assert!(long.chars().count() <= 123);
    let ours = AgentStateNotification {
        url: Some("/?panel=session&session=mac%3As1".into()),
        ..raw
    };
    assert_eq!(
        ours.public().url.as_deref(),
        Some("/?panel=session&session=mac%3As1")
    );
}

#[test]
fn seal_seqs_persist_atomically_across_push_store_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let key1 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    let key2 = "Hh0bGhkYFxUUExIREA8ODQwLCgoJCAcGBQQDAgEA_wA";

    let store = PushStore::load(Some(path.clone()));
    store
        .set_device_seal_key("dev-1", Some(key1.to_string()))
        .unwrap();
    assert_eq!(store.next_seal_seq("dev-1").unwrap(), 1);
    assert_eq!(store.next_seal_seq("dev-1").unwrap(), 2);
    drop(store);

    // Reloading must continue strictly above the pre-restart seq (stride high-water floor),
    // never reusing seq=1 or seq=2.
    let reloaded = PushStore::load(Some(path.clone()));
    let after_reload = reloaded.next_seal_seq("dev-1").unwrap();
    assert!(
        after_reload > 2,
        "reloaded seq {after_reload} must be strictly greater than pre-restart seq 2"
    );

    // Re-registering the same seal key keeps the monotonic sequence floor.
    reloaded
        .set_device_seal_key("dev-1", Some(key1.to_string()))
        .unwrap();
    assert_eq!(reloaded.next_seal_seq("dev-1").unwrap(), after_reload + 1);

    // Rotating to a different seal key resets the sequence counter to 1.
    reloaded
        .set_device_seal_key("dev-1", Some(key2.to_string()))
        .unwrap();
    assert_eq!(reloaded.next_seal_seq("dev-1").unwrap(), 1);

    let reloaded2 = PushStore::load(Some(path));
    let after_reload2 = reloaded2.next_seal_seq("dev-1").unwrap();
    assert!(
        after_reload2 > 1,
        "reloaded seq {after_reload2} after key rotation must be strictly greater than 1"
    );
}

#[test]
fn next_seal_seq_fails_closed_and_rolls_back_on_persist_error() {
    let dir = tempfile::tempdir().unwrap();
    let sub_dir = dir.path().join("store-dir");
    let path = sub_dir.join(PUSH_SUBSCRIPTIONS_FILE);
    let key1 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    let store = PushStore::load(Some(path.clone()));
    store
        .set_device_seal_key("dev-1", Some(key1.to_string()))
        .unwrap();
    // Advance up to the end of the first persisted stride so the very next call must persist.
    for expected in 1..=SEAL_SEQ_PERSIST_STRIDE {
        assert_eq!(store.next_seal_seq("dev-1").unwrap(), expected);
    }

    // Replace parent directory with a regular file so atomic persist fails (ENOTDIR even as root).
    let backup_dir = dir.path().join("store-dir-bak");
    std::fs::rename(&sub_dir, &backup_dir).unwrap();
    std::fs::write(&sub_dir, b"not-a-directory").unwrap();

    assert!(store.next_seal_seq("dev-1").is_err());

    // Restore directory and verify neither in-memory nor persisted seq skipped past the stride.
    std::fs::remove_file(&sub_dir).unwrap();
    std::fs::rename(&backup_dir, &sub_dir).unwrap();
    let next = store.next_seal_seq("dev-1").unwrap();
    assert_eq!(next, SEAL_SEQ_PERSIST_STRIDE + 1);

    let reloaded = PushStore::load(Some(path));
    let after_reload = reloaded.next_seal_seq("dev-1").unwrap();
    assert!(
        after_reload > next,
        "reloaded seq {after_reload} must be strictly greater than {next}"
    );
}

#[test]
fn sealed_push_matches_contracts_notification_wire_vectors() {
    use crate::apns::ApnsPayload;
    use base64::Engine as _;
    use ferryx_remote_core::push_seal::{
        decode_key_b64, seal_push_envelope_with_nonce, unseal_push_envelope,
    };

    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/notification-wire-vectors.json"
    ))
    .unwrap();
    let sealed = &vectors["sealedPush"];
    let master_key = decode_key_b64(sealed["masterKeyB64url"].as_str().unwrap()).unwrap();

    // Validate alert envelope generation against the vector nonce & plaintext.
    let alert_nonce_vec = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            sealed["alert"]["apns"]["envelope"]["nonce"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
    let alert_nonce: [u8; 12] = alert_nonce_vec.try_into().unwrap();
    let notif = AgentStateNotification {
        agent_id: "mac:sess-abc".into(),
        agent_name: "Claude".into(),
        worktree: Some("feature-x".into()),
        state: "decision".into(),
        title: "Decision needed".into(),
        body: "Claude in feature-x".into(),
        url: Some("/?panel=decision&session=mac%3Asess-abc".into()),
    };
    let pt = format_agent_push_payload_with_loudness(&notif, AlertLoudness::TimeSensitive).unwrap();
    assert_eq!(pt, sealed["alert"]["plaintext"].as_str().unwrap());

    let alert_skey = sealed["alert"]["apns"]["envelope"]["structural_key"]
        .as_str()
        .unwrap();
    let env = seal_push_envelope_with_nonce(
        &master_key,
        "dev-grant-01",
        "notif-0001",
        "decision",
        42,
        alert_skey,
        &alert_nonce,
        pt.as_bytes(),
    )
    .unwrap();
    let apns = ApnsPayload::sealed(env, AlertLoudness::TimeSensitive);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&apns.to_json().unwrap()).unwrap(),
        sealed["alert"]["apns"]
    );

    // Validate clear envelope generation against the vector nonce & plaintext.
    let clear_nonce_vec = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            sealed["clear"]["apns"]["envelope"]["nonce"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
    let clear_nonce: [u8; 12] = clear_nonce_vec.try_into().unwrap();
    let clear_skey = sealed["clear"]["apns"]["envelope"]["structural_key"]
        .as_str()
        .unwrap();
    let clear_env = seal_push_envelope_with_nonce(
        &master_key,
        "dev-grant-01",
        "notif-0002",
        "clear",
        43,
        clear_skey,
        &clear_nonce,
        sealed["clear"]["plaintext"].as_str().unwrap().as_bytes(),
    )
    .unwrap();
    let clear_apns = ApnsPayload::clear(clear_env.clone());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&clear_apns.to_json().unwrap()).unwrap(),
        sealed["clear"]["apns"]
    );
    assert_eq!(
        String::from_utf8(unseal_push_envelope(&master_key, &clear_env).unwrap()).unwrap(),
        sealed["clear"]["plaintext"].as_str().unwrap()
    );
}

#[test]
fn revoke_and_retain_prune_seal_keys_and_seal_seqs_and_roll_back_on_persist_error() {
    let dir = tempfile::tempdir().unwrap();
    let sub_dir = dir.path().join("store-dir");
    let path = sub_dir.join(PUSH_SUBSCRIPTIONS_FILE);
    let key1 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    let key2 = "Hh0bGhkYFxUUExIREA8ODQwLCgoJCAcGBQQDAgEA_wA";

    let store = PushStore::load(Some(path.clone()));
    store
        .subscribe_apns("dev-1", &"11".repeat(32), ApnsEnvironment::Sandbox, true)
        .unwrap();
    store
        .subscribe_apns("dev-2", &"22".repeat(32), ApnsEnvironment::Sandbox, true)
        .unwrap();
    store
        .subscribe_apns("dev-3", &"33".repeat(32), ApnsEnvironment::Sandbox, true)
        .unwrap();
    for (dev, key) in [
        ("dev-1", key1),
        ("dev-2", key2),
        ("dev-3", key1),
        ("dev-orphan", key2),
    ] {
        store
            .set_device_seal_key(dev, Some(key.to_string()))
            .unwrap();
        assert_eq!(store.next_seal_seq(dev).unwrap(), 1);
        assert_eq!(store.next_seal_seq(dev).unwrap(), 2);
    }

    // Revoking dev-1 removes its APNs token, seal key, and seal seq on disk without touching others.
    store.revoke_apns_device("dev-1").unwrap();
    assert!(store.apns_for_device("dev-1").is_empty());
    assert!(store.device_seal_key("dev-1").is_none());
    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(persisted["seal_keys"].get("dev-1").is_none());
    assert!(persisted["seal_seqs"].get("dev-1").is_none());
    assert_eq!(persisted["seal_seqs"]["dev-2"], SEAL_SEQ_PERSIST_STRIDE);
    assert_eq!(persisted["seal_seqs"]["dev-3"], SEAL_SEQ_PERSIST_STRIDE);

    // Retaining only dev-3 prunes both dev-2 (with token) and dev-orphan (seal-only, no token).
    store
        .retain_apns_devices(|device_id| device_id == "dev-3")
        .unwrap();
    assert_eq!(store.list_apns().len(), 1);
    assert_eq!(store.list_apns()[0].device_id, "dev-3");
    assert!(store.device_seal_key("dev-2").is_none());
    assert!(store.device_seal_key("dev-orphan").is_none());
    assert_eq!(store.device_seal_key("dev-3").as_deref(), Some(key1));
    let persisted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(persisted["seal_keys"].get("dev-2").is_none());
    assert!(persisted["seal_keys"].get("dev-orphan").is_none());
    assert!(persisted["seal_seqs"].get("dev-2").is_none());
    assert!(persisted["seal_seqs"].get("dev-orphan").is_none());
    assert_eq!(persisted["seal_seqs"]["dev-3"], SEAL_SEQ_PERSIST_STRIDE);

    // Persisting failure rolls back apns, seal_keys, and seal_seqs atomically.
    let backup_dir = dir.path().join("store-dir-bak");
    std::fs::rename(&sub_dir, &backup_dir).unwrap();
    std::fs::write(&sub_dir, b"not-a-directory").unwrap();

    assert!(store.revoke_apns_device("dev-3").is_err());
    assert_eq!(store.apns_for_device("dev-3").len(), 1);
    assert_eq!(store.device_seal_key("dev-3").as_deref(), Some(key1));

    assert!(store.retain_apns_devices(|_| false).is_err());
    assert_eq!(store.apns_for_device("dev-3").len(), 1);
    assert_eq!(store.device_seal_key("dev-3").as_deref(), Some(key1));

    std::fs::remove_file(&sub_dir).unwrap();
    std::fs::rename(&backup_dir, &sub_dir).unwrap();
    // Sequence was not cleared by either failed prune, so next seq continues at 3.
    assert_eq!(store.next_seal_seq("dev-3").unwrap(), 3);
}

#[test]
fn phone_loudness_explicit_null_resets_override_while_absent_keys_preserve() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let store = PushStore::load(Some(path.clone()));
    let token = "ab".repeat(32);
    store
        .subscribe_apns("d1", &token, ApnsEnvironment::Sandbox, true)
        .unwrap();

    let set_all: PushPreferences = serde_json::from_value(serde_json::json!({
        "phoneLoudness": {
            "decision": "active",
            "finished": "timeSensitive",
            "error": "passive"
        }
    }))
    .unwrap();
    assert_eq!(store.set_preferences("d1", &set_all).unwrap(), 1);
    let sub = &store.apns_for_device("d1")[0];
    assert_eq!(sub.loudness.decision, Some(AlertLoudness::Active));
    assert_eq!(sub.loudness.finished, Some(AlertLoudness::TimeSensitive));
    assert_eq!(sub.loudness.error, Some(AlertLoudness::Passive));

    // Explicit `null` clears `decision` back to default; absent `finished` is preserved;
    // explicit `"active"` updates `error`.
    let patch: PushPreferences = serde_json::from_value(serde_json::json!({
        "phoneLoudness": {
            "decision": null,
            "error": "active"
        }
    }))
    .unwrap();
    assert_eq!(store.set_preferences("d1", &patch).unwrap(), 1);

    let reloaded = PushStore::load(Some(path));
    let sub = &reloaded.apns_for_device("d1")[0];
    assert_eq!(sub.loudness.decision, None);
    assert_eq!(
        sub.loudness.resolve(PushKind::Decision),
        AlertLoudness::TimeSensitive
    );
    assert_eq!(sub.loudness.finished, Some(AlertLoudness::TimeSensitive));
    assert_eq!(sub.loudness.error, Some(AlertLoudness::Active));

    // Subscribe request payload also supports explicit `null` reset.
    let sub_req: PushApnsSubscribeRequest = serde_json::from_value(serde_json::json!({
        "token": token,
        "phoneLoudness": { "finished": null }
    }))
    .unwrap();
    assert_eq!(
        reloaded
            .set_preferences(
                "d1",
                &PushPreferences {
                    phone_loudness: sub_req.phone_loudness,
                    ..Default::default()
                },
            )
            .unwrap(),
        1
    );
    assert_eq!(reloaded.apns_for_device("d1")[0].loudness.finished, None);
}

#[test]
fn next_seal_seq_stride_amortizes_disk_writes_and_survives_unrelated_persists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    let store = PushStore::load(Some(path.clone()));
    store
        .set_device_seal_key("dev-stride", Some(key.to_string()))
        .unwrap();

    // First call persists the high-water floor (`SEAL_SEQ_PERSIST_STRIDE`).
    assert_eq!(store.next_seal_seq("dev-stride").unwrap(), 1);
    let raw_after_first = std::fs::read_to_string(&path).unwrap();
    let parsed_first: serde_json::Value = serde_json::from_str(&raw_after_first).unwrap();
    assert_eq!(
        parsed_first["seal_seqs"]["dev-stride"].as_u64(),
        Some(SEAL_SEQ_PERSIST_STRIDE)
    );

    // An unrelated persist (muting a session) must NOT clobber the high-water floor downward.
    assert!(store.set_session_muted("mac:s1", true).unwrap());
    let parsed_after_mute: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        parsed_after_mute["seal_seqs"]["dev-stride"].as_u64(),
        Some(SEAL_SEQ_PERSIST_STRIDE)
    );

    // Calls 2..=64 stay in-memory and never touch disk; call 65 advances floor to 128.
    for expected in 2..=SEAL_SEQ_PERSIST_STRIDE {
        assert_eq!(store.next_seal_seq("dev-stride").unwrap(), expected);
    }
    assert_eq!(
        store.next_seal_seq("dev-stride").unwrap(),
        SEAL_SEQ_PERSIST_STRIDE + 1
    );
    let parsed_second: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        parsed_second["seal_seqs"]["dev-stride"].as_u64(),
        Some(SEAL_SEQ_PERSIST_STRIDE * 2)
    );

    // Reloading after crash/restart resumes strictly above the persisted floor.
    let reloaded = PushStore::load(Some(path));
    assert_eq!(
        reloaded.next_seal_seq("dev-stride").unwrap(),
        SEAL_SEQ_PERSIST_STRIDE * 2 + 1
    );
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_next_seal_seq_10wh() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PUSH_SUBSCRIPTIONS_FILE);
    let key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    let store = PushStore::load(Some(path));
    store
        .set_device_seal_key("dev-bench", Some(key.to_string()))
        .unwrap();

    const ITERS: u64 = 2_048;
    let start = std::time::Instant::now();
    for expected in 1..=ITERS {
        assert_eq!(store.next_seal_seq("dev-bench").unwrap(), expected);
    }
    let elapsed = start.elapsed();
    let us_per_op = (elapsed.as_secs_f64() * 1_000_000.0) / ITERS as f64;
    println!(
        "10WH_BENCH ferryx_remote_push::next_seal_seq iters={ITERS} stride={SEAL_SEQ_PERSIST_STRIDE} elapsed_ms={:.2} us_per_op={:.2}",
        elapsed.as_secs_f64() * 1_000.0,
        us_per_op
    );
}
