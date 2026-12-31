use crate::model::{AttentionSnapshot, NavigationTarget, NotificationSettings};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

const WIRE_VECTORS_JSON: &str = include_str!("../../../contracts/notification-wire-vectors.json");

#[derive(Debug, Deserialize)]
struct SealedEnvelopeFixture {
    v: u8,
    grant: String,
    id: String,
    kind: String,
    seq: u64,
    structural_key: String,
    nonce: String,
    ct: String,
}

fn derive_push_key(master_key: &[u8]) -> [u8; 32] {
    let zero_salt = [0u8; 32];
    let mut prk_mac =
        <Hmac<Sha256> as Mac>::new_from_slice(&zero_salt).expect("HMAC key accepts 32 bytes");
    prk_mac.update(master_key);
    let prk = prk_mac.finalize().into_bytes();

    let mut expand_input = Vec::from(b"ferryx-push-seal-v1".as_slice());
    expand_input.push(0x01);
    let mut okm_mac =
        <Hmac<Sha256> as Mac>::new_from_slice(&prk).expect("HMAC key accepts 32 bytes");
    okm_mac.update(&expand_input);
    let tag = okm_mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&tag);
    out
}

pub fn canonical_aad(
    version: u8,
    grant: &str,
    id: &str,
    kind: &str,
    seq: u64,
    structural_key: &str,
) -> Vec<u8> {
    let grant_bytes = grant.as_bytes();
    let id_bytes = id.as_bytes();
    let kind_bytes = kind.as_bytes();
    let skey_bytes = structural_key.as_bytes();
    let mut aad = Vec::with_capacity(
        1 + 4
            + grant_bytes.len()
            + 4
            + id_bytes.len()
            + 4
            + kind_bytes.len()
            + 8
            + 4
            + skey_bytes.len(),
    );
    aad.push(version);
    aad.extend_from_slice(&(grant_bytes.len() as u32).to_be_bytes());
    aad.extend_from_slice(grant_bytes);
    aad.extend_from_slice(&(id_bytes.len() as u32).to_be_bytes());
    aad.extend_from_slice(id_bytes);
    aad.extend_from_slice(&(kind_bytes.len() as u32).to_be_bytes());
    aad.extend_from_slice(kind_bytes);
    aad.extend_from_slice(&seq.to_be_bytes());
    aad.extend_from_slice(&(skey_bytes.len() as u32).to_be_bytes());
    aad.extend_from_slice(skey_bytes);
    aad
}

fn try_unseal_envelope(master_key: &[u8; 32], env: &SealedEnvelopeFixture) -> Result<String, ()> {
    let nonce_bytes = URL_SAFE_NO_PAD.decode(&env.nonce).map_err(|_| ())?;
    if nonce_bytes.len() != 12 {
        return Err(());
    }
    let ct_bytes = URL_SAFE_NO_PAD.decode(&env.ct).map_err(|_| ())?;
    let key = derive_push_key(master_key);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| ())?;
    let aad = canonical_aad(
        env.v,
        &env.grant,
        &env.id,
        &env.kind,
        env.seq,
        &env.structural_key,
    );
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &ct_bytes,
                aad: &aad,
            },
        )
        .map_err(|_| ())?;
    String::from_utf8(plaintext).map_err(|_| ())
}

fn unseal_envelope(master_key: &[u8; 32], env: &SealedEnvelopeFixture) -> String {
    assert_eq!(env.v, 1);
    try_unseal_envelope(master_key, env)
        .expect("AES-256-GCM decryption with canonical AAD must succeed")
}

#[test]
fn wire_vectors_round_trip_domain_models() {
    let root: Value = serde_json::from_str(WIRE_VECTORS_JSON).expect("valid JSON fixture");

    let snap: AttentionSnapshot =
        serde_json::from_value(root["attentionSnapshot"].clone()).expect("AttentionSnapshot");
    assert_eq!(snap.revision, 7);
    assert_eq!(snap.counts.dock_badge, 1);
    assert_eq!(snap.counts.mail_badge, 1);
    assert_eq!(snap.stage.len(), 1);
    assert_eq!(snap.center.len(), 1);
    let re_snap = serde_json::to_value(&snap).unwrap();
    assert_eq!(re_snap["counts"]["dockBadge"], 1);

    let targets: Vec<NavigationTarget> =
        serde_json::from_value(root["navigationTargets"].clone()).expect("NavigationTargets");
    assert_eq!(targets.len(), 5);
    assert_eq!(
        serde_json::from_value::<Vec<NavigationTarget>>(serde_json::to_value(&targets).unwrap())
            .unwrap(),
        targets
    );

    let settings: NotificationSettings =
        serde_json::from_value(root["notificationSettings"].clone()).expect("NotificationSettings");
    assert!(settings.osc_notifications);
    assert!(!settings.notify_on_finish);
    assert!(!settings.include_mail_in_dock_badge);
    assert!(settings.phone_error_enabled);
    assert_eq!(
        serde_json::from_value::<NotificationSettings>(serde_json::to_value(&settings).unwrap())
            .unwrap(),
        settings
    );
}

#[test]
fn wire_vectors_sealed_alert_and_clear_decrypt_with_push_seal_algorithm() {
    let root: Value = serde_json::from_str(WIRE_VECTORS_JSON).expect("valid JSON fixture");
    let sealed = &root["sealedPush"];

    assert_eq!(sealed["iosUserInfoUrlKey"], "url");
    assert_eq!(sealed["androidDeepLinkExtra"], "ferryx_deep_link");

    let master_bytes = URL_SAFE_NO_PAD
        .decode(sealed["masterKeyB64url"].as_str().unwrap())
        .unwrap();
    let master_key: [u8; 32] = master_bytes.try_into().unwrap();
    assert_eq!(
        URL_SAFE_NO_PAD.encode(derive_push_key(&master_key)),
        sealed["derivedKeyB64url"].as_str().unwrap()
    );

    // Alert vector
    let alert_apns = &sealed["alert"]["apns"];
    assert_eq!(alert_apns["aps"]["mutable-content"], 1);
    assert_eq!(alert_apns["aps"]["interruption-level"], "time-sensitive");
    assert_eq!(
        alert_apns["aps"]["thread-id"],
        "decision:sess-abc:tool_approval"
    );
    let alert_env: SealedEnvelopeFixture =
        serde_json::from_value(alert_apns["envelope"].clone()).unwrap();
    assert_eq!(alert_env.seq, 42);
    assert_eq!(alert_env.structural_key, "decision:sess-abc:tool_approval");
    let alert_aad_hex = format!(
        "{:x}",
        Sha256::digest(canonical_aad(
            alert_env.v,
            &alert_env.grant,
            &alert_env.id,
            &alert_env.kind,
            alert_env.seq,
            &alert_env.structural_key,
        ))
    );
    assert_eq!(
        alert_aad_hex,
        sealed["alert"]["aadSha256Hex"].as_str().unwrap()
    );
    let alert_pt = unseal_envelope(&master_key, &alert_env);
    assert_eq!(alert_pt, sealed["alert"]["plaintext"].as_str().unwrap());
    let alert_json: Value = serde_json::from_str(&alert_pt).unwrap();
    assert_eq!(
        alert_json["url"],
        sealed["alert"]["expectedUrl"].as_str().unwrap()
    );
    assert_eq!(
        alert_json["loudness"],
        sealed["alert"]["expectedLoudness"].as_str().unwrap()
    );

    // Tampering seq, structural_key, or v must fail AEAD authentication.
    let tampered_seq = SealedEnvelopeFixture {
        seq: alert_env.seq + 1,
        ..serde_json::from_value(alert_apns["envelope"].clone()).unwrap()
    };
    assert!(try_unseal_envelope(&master_key, &tampered_seq).is_err());

    let tampered_skey = SealedEnvelopeFixture {
        structural_key: "decision:other:tool_approval".to_string(),
        ..serde_json::from_value(alert_apns["envelope"].clone()).unwrap()
    };
    assert!(try_unseal_envelope(&master_key, &tampered_skey).is_err());

    let tampered_v = SealedEnvelopeFixture {
        v: alert_env.v + 1,
        ..serde_json::from_value(alert_apns["envelope"].clone()).unwrap()
    };
    assert!(try_unseal_envelope(&master_key, &tampered_v).is_err());

    // Clear vector
    let clear_apns = &sealed["clear"]["apns"];
    assert_eq!(clear_apns["aps"]["content-available"], 1);
    assert!(clear_apns["aps"].get("mutable-content").is_none());
    assert!(clear_apns["aps"].get("alert").is_none());
    assert!(clear_apns["aps"].get("sound").is_none());
    let clear_env: SealedEnvelopeFixture =
        serde_json::from_value(clear_apns["envelope"].clone()).unwrap();
    assert_eq!(clear_env.seq, 43);
    assert_eq!(clear_env.kind, "clear");
    let clear_aad_hex = format!(
        "{:x}",
        Sha256::digest(canonical_aad(
            clear_env.v,
            &clear_env.grant,
            &clear_env.id,
            &clear_env.kind,
            clear_env.seq,
            &clear_env.structural_key,
        ))
    );
    assert_eq!(
        clear_aad_hex,
        sealed["clear"]["aadSha256Hex"].as_str().unwrap()
    );
    let clear_pt = unseal_envelope(&master_key, &clear_env);
    assert_eq!(clear_pt, sealed["clear"]["plaintext"].as_str().unwrap());
}
