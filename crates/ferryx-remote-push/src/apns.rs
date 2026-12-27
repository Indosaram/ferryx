//! Native iOS push (APNs) for the Ferryx companion app: agent payloads and subscriptions. The
//! credentials and HTTP/2 transport are in `ferryx-push`.
//!
//! The only way an app installed from the App Store or TestFlight can be alerted is APNs, which
//! is what this module sends.

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub use ferryx_push::apns::{
    redact_token, ApnsCredentials, ApnsEnvironment, ApnsError, ApnsOutcome, ApnsRequest,
    ApnsSender, ApnsTokenCache,
};

/// Apple keeps an undelivered agent alert this long at most.
const APNS_EXPIRY_SECS: u64 = 60 * 60;

/// A registered iOS device: the APNs device token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApnsSubscription {
    pub device_id: String,
    /// Hex, as APNs prints it; the path component of the request.
    pub token: String,
    #[serde(default)]
    pub environment: ApnsEnvironment,
    #[serde(default = "default_true")]
    pub needs_input: bool,
    /// When a finished turn alerts this install (default: long turns only).
    #[serde(default)]
    pub finished_mode: crate::push::FinishedMode,
    /// Error alerts are on unless the owner turned them off.
    #[serde(default = "default_true")]
    pub error_enabled: bool,
    #[serde(default)]
    pub loudness: crate::push::LoudnessOverrides,
}

fn default_true() -> bool {
    true
}

impl ApnsSubscription {
    /// A device token is 32 bytes of hex. Anything else is a client bug, not a delivery failure.
    pub fn valid_token(token: &str) -> bool {
        token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit())
    }
}

/// `url` is the panel deep link a tap opens; `envelope` carries the E2EE sealed push payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApnsPayload {
    pub aps: Aps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The backend session id, so a tap can target the exact card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// E2EE sealed envelope (AES-256-GCM + AAD) unsealed by the mobile Notification Service
    /// Extension when a per-grant seal key is registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelope: Option<ferryx_remote_core::push_seal::SealedEnvelope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Aps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<ApsAlert>,
    /// Absent for a passive alert or silent clear: it is listed quietly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<String>,
    /// Collapse several decisions or alerts for one structural key / session into the newest.
    #[serde(rename = "thread-id", default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// How hard the alert interrupts (`passive`, `active`, `time-sensitive`), decoupled from the
    /// alert's severity.
    #[serde(
        rename = "interruption-level",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub interruption_level: Option<String>,
    #[serde(
        rename = "mutable-content",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub mutable_content: Option<u8>,
    #[serde(
        rename = "content-available",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub content_available: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApsAlert {
    pub title: String,
    pub body: String,
}

impl ApnsPayload {
    /// A decision alert: time-sensitive by default.
    pub fn decision(
        title: &str,
        body: &str,
        url: Option<String>,
        agent_id: Option<String>,
    ) -> Self {
        Self::alert(
            title,
            body,
            url,
            agent_id,
            crate::push::AlertLoudness::TimeSensitive,
        )
    }

    /// Any alert at `loudness`. `url` is the canonical panel deep link.
    pub fn alert(
        title: &str,
        body: &str,
        url: Option<String>,
        agent_id: Option<String>,
        loudness: crate::push::AlertLoudness,
    ) -> Self {
        let passive = loudness == crate::push::AlertLoudness::Passive;
        Self {
            aps: Aps {
                alert: Some(ApsAlert {
                    title: title.to_string(),
                    body: body.to_string(),
                }),
                sound: (!passive).then(|| "default".to_string()),
                thread_id: agent_id.clone(),
                interruption_level: Some(loudness.interruption_level().to_string()),
                mutable_content: None,
                content_available: None,
            },
            url,
            agent_id,
            envelope: None,
        }
    }

    /// E2EE sealed alert payload: scrubbed fallback alert + `mutable-content: 1` +
    /// `thread-id: structural_key` + `envelope`. The mobile NSE decrypts the plaintext JSON
    /// (carrying title, body, canonical `"url"`, and `"loudness"`).
    pub fn sealed(
        envelope: ferryx_remote_core::push_seal::SealedEnvelope,
        loudness: crate::push::AlertLoudness,
    ) -> Self {
        let thread_id =
            (!envelope.structural_key.is_empty()).then(|| envelope.structural_key.clone());
        Self {
            aps: Aps {
                alert: Some(ApsAlert {
                    title: "Ferryx".to_string(),
                    body: "New notification".to_string(),
                }),
                sound: None,
                thread_id,
                interruption_level: Some(loudness.interruption_level().to_string()),
                mutable_content: Some(1),
                content_available: None,
            },
            url: None,
            agent_id: None,
            envelope: Some(envelope),
        }
    }

    /// Silent background withdrawal payload (`kind: "clear"`) instructing the mobile app's
    /// background remote-notification handler to remove delivered notifications matching
    /// `envelope.structural_key`. Omits `mutable-content` so iOS routes it strictly as a
    /// silent background push (`apns-push-type: background`, `apns-priority: 5`).
    pub fn clear(envelope: ferryx_remote_core::push_seal::SealedEnvelope) -> Self {
        let thread_id =
            (!envelope.structural_key.is_empty()).then(|| envelope.structural_key.clone());
        Self {
            aps: Aps {
                alert: None,
                sound: None,
                thread_id,
                interruption_level: None,
                mutable_content: None,
                content_available: Some(1),
            },
            url: None,
            agent_id: None,
            envelope: Some(envelope),
        }
    }

    pub fn to_json(&self) -> Result<String, ApnsError> {
        serde_json::to_string(self).map_err(|error| ApnsError::Transport(error.to_string()))
    }
}

/// Posts one agent notification: a silent clear goes as a background push, everything else as
/// an immediate alert.
pub async fn send(
    sender: &ApnsSender,
    sub: &ApnsSubscription,
    payload: &ApnsPayload,
) -> ApnsOutcome {
    if !ApnsSubscription::valid_token(&sub.token) {
        return ApnsOutcome::Gone;
    }
    let body = match payload.to_json() {
        Ok(body) => body,
        Err(error) => return ApnsOutcome::Failed(error.to_string()),
    };
    let is_silent_clear = payload.aps.alert.is_none() && payload.aps.content_available == Some(1);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let request = ApnsRequest {
        push_type: if is_silent_clear {
            "background"
        } else {
            "alert"
        },
        priority: if is_silent_clear { 5 } else { 10 },
        expiration: now + APNS_EXPIRY_SECS,
        collapse_id: None,
        body,
    };
    sender.send(sub.environment, &sub.token, &request).await
}

/// Shared handle: the gateway holds one, and fan-out clones the `Arc`.
pub type SharedApns = Arc<ApnsSender>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_32_byte_hex_token_is_accepted() {
        assert!(ApnsSubscription::valid_token(&"ab".repeat(32)));
        assert!(!ApnsSubscription::valid_token(""));
        assert!(!ApnsSubscription::valid_token(&"ab".repeat(31)));
        assert!(!ApnsSubscription::valid_token(&"zz".repeat(32)));
    }

    #[test]
    fn the_payload_matches_the_shape_the_app_reads() {
        let payload = ApnsPayload::decision(
            "Decision needed",
            "claude in ferryx/pane",
            Some("/?panel=decision&session=mac%3As1".into()),
            Some("mac:s1".into()),
        );
        let json: serde_json::Value = serde_json::from_str(&payload.to_json().unwrap()).unwrap();
        assert_eq!(json["aps"]["alert"]["title"], "Decision needed");
        assert_eq!(json["aps"]["alert"]["body"], "claude in ferryx/pane");
        assert_eq!(json["aps"]["sound"], "default");
        assert_eq!(json["aps"]["interruption-level"], "time-sensitive");
        // The canonical panel link, so the client parser reads it as it stands.
        assert_eq!(json["url"], "/?panel=decision&session=mac%3As1");
        assert_eq!(json["agent_id"], "mac:s1");
    }

    #[test]
    fn interruption_level_follows_loudness_not_severity() {
        use crate::push::{AlertLoudness, PushKind};
        for (loudness, level, sound) in [
            (AlertLoudness::Passive, "passive", None),
            (AlertLoudness::Active, "active", Some("default")),
            (
                AlertLoudness::TimeSensitive,
                "time-sensitive",
                Some("default"),
            ),
        ] {
            let payload = ApnsPayload::alert(
                "Turn finished",
                "claude",
                Some("/?panel=session&session=mac%3As1".into()),
                Some("mac:s1".into()),
                loudness,
            );
            let json: serde_json::Value =
                serde_json::from_str(&payload.to_json().unwrap()).unwrap();
            assert_eq!(json["aps"]["interruption-level"], level);
            assert_eq!(json["aps"]["sound"].as_str(), sound);
            assert_eq!(json["url"], "/?panel=session&session=mac%3As1");
        }
        assert_eq!(
            PushKind::Decision.default_loudness(),
            AlertLoudness::TimeSensitive
        );
        assert_eq!(PushKind::Error.default_loudness(), AlertLoudness::Active);
        assert_eq!(
            PushKind::Finished.default_loudness(),
            AlertLoudness::Passive
        );
    }

    #[test]
    fn an_older_stored_registration_gains_the_default_alert_switches() {
        let stored: ApnsSubscription =
            serde_json::from_value(serde_json::json!({"deviceId": "d", "token": "ab".repeat(32)}))
                .unwrap();
        assert!(stored.needs_input && stored.error_enabled);
        assert_eq!(stored.finished_mode, crate::push::FinishedMode::LongTurns);
        assert_eq!(stored.loudness, crate::push::LoudnessOverrides::default());
    }

    #[test]
    fn sealed_and_clear_payloads_match_notification_wire_vectors() {
        use crate::push::AlertLoudness;
        use ferryx_remote_core::push_seal::SealedEnvelope;

        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contracts/notification-wire-vectors.json"
        ))
        .unwrap();

        let alert_expected = &vectors["sealedPush"]["alert"]["apns"];
        let alert_env: SealedEnvelope =
            serde_json::from_value(alert_expected["envelope"].clone()).unwrap();
        let sealed = ApnsPayload::sealed(alert_env, AlertLoudness::TimeSensitive);
        let sealed_json: serde_json::Value =
            serde_json::from_str(&sealed.to_json().unwrap()).unwrap();
        assert_eq!(sealed_json, *alert_expected);

        let clear_expected = &vectors["sealedPush"]["clear"]["apns"];
        let clear_env: SealedEnvelope =
            serde_json::from_value(clear_expected["envelope"].clone()).unwrap();
        let clear = ApnsPayload::clear(clear_env);
        let clear_json: serde_json::Value =
            serde_json::from_str(&clear.to_json().unwrap()).unwrap();
        assert_eq!(clear_json["aps"]["content-available"], 1);
        assert!(clear_json["aps"].get("mutable-content").is_none());
        assert!(clear_json["aps"].get("alert").is_none());
        assert_eq!(clear_json, *clear_expected);
    }
}
