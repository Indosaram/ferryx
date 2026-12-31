//! The eight payloads the relay sends to a phone, decoded from an FCM data map (every value a
//! string) or from the APNs `ferryx` object (plus its top-level `envelope`). The wire form is
//! pinned by `crates/ferryx-push/fixtures`.

use serde_json::{Map, Value};

use crate::push_seal::SealedEnvelope;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignalKind {
    RegistrationNonce,
    GmailChanged,
    OutlookArrived,
    WatchedArrived,
    SubscriptionAction,
    RefreshPulse,
    AttentionNotice,
    SealedEnvelope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriptionAction {
    Reauthorize,
    Recreate,
    Resync { reason: String, state: i64 },
    WatcherLost { reason: String, state: i64 },
}

#[derive(Clone, PartialEq, Eq)]
pub enum MailSignal {
    RegistrationNonce {
        nonce: String,
    },
    GmailChanged {
        mailbox: String,
    },
    OutlookArrived {
        mailbox: String,
    },
    WatchedArrived {
        mailbox: String,
    },
    SubscriptionAction {
        mailbox: String,
        action: SubscriptionAction,
    },
    RefreshPulse,
    AttentionNotice,
    SealedEnvelope {
        envelope: SealedEnvelope,
    },
}

impl std::fmt::Debug for MailSignal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The registration nonce proves who holds the push token.
        formatter
            .debug_tuple("MailSignal")
            .field(&self.kind())
            .finish_non_exhaustive()
    }
}

impl MailSignal {
    pub fn kind(&self) -> SignalKind {
        match self {
            Self::RegistrationNonce { .. } => SignalKind::RegistrationNonce,
            Self::GmailChanged { .. } => SignalKind::GmailChanged,
            Self::OutlookArrived { .. } => SignalKind::OutlookArrived,
            Self::WatchedArrived { .. } => SignalKind::WatchedArrived,
            Self::SubscriptionAction { .. } => SignalKind::SubscriptionAction,
            Self::RefreshPulse => SignalKind::RefreshPulse,
            Self::AttentionNotice => SignalKind::AttentionNotice,
            Self::SealedEnvelope { .. } => SignalKind::SealedEnvelope,
        }
    }

    /// `None` for an unknown kind or a payload missing what its kind needs.
    pub fn parse(fields: &Map<String, Value>) -> Option<Self> {
        let text = |name: &str| {
            fields
                .get(name)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let number = |name: &str| match fields.get(name)? {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        };
        Some(match fields.get("kind")?.as_str()? {
            "registration-nonce" => Self::RegistrationNonce {
                nonce: text("nonce")?,
            },
            "gmail-changed" => Self::GmailChanged {
                mailbox: text("mailbox")?,
            },
            "outlook-arrived" => Self::OutlookArrived {
                mailbox: text("mailbox")?,
            },
            "watched-arrived" => Self::WatchedArrived {
                mailbox: text("mailbox")?,
            },
            "subscription-action" => Self::SubscriptionAction {
                mailbox: text("mailbox")?,
                action: match text("action")?.as_str() {
                    "reauthorize" => SubscriptionAction::Reauthorize,
                    "recreate" => SubscriptionAction::Recreate,
                    "resync" => SubscriptionAction::Resync {
                        reason: text("reason")?,
                        state: number("state")?,
                    },
                    "watcher-lost" => SubscriptionAction::WatcherLost {
                        reason: text("reason")?,
                        state: number("state")?,
                    },
                    _ => return None,
                },
            },
            "refresh-pulse" => Self::RefreshPulse,
            "attention-notice" => Self::AttentionNotice,
            "sealed-envelope" => Self::SealedEnvelope {
                envelope: match fields.get("envelope")? {
                    Value::String(raw) => serde_json::from_str(raw).ok()?,
                    object => serde_json::from_value(object.clone()).ok()?,
                },
            },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::fields_from_apns;

    const FIXTURES: [&str; 8] = [
        include_str!("../../../ferryx-push/fixtures/attention-notice.json"),
        include_str!("../../../ferryx-push/fixtures/gmail-changed.json"),
        include_str!("../../../ferryx-push/fixtures/outlook-arrived.json"),
        include_str!("../../../ferryx-push/fixtures/refresh-pulse.json"),
        include_str!("../../../ferryx-push/fixtures/registration-nonce.json"),
        include_str!("../../../ferryx-push/fixtures/sealed-envelope.json"),
        include_str!("../../../ferryx-push/fixtures/subscription-action.json"),
        include_str!("../../../ferryx-push/fixtures/watched-arrived.json"),
    ];

    #[test]
    fn both_providers_decode_every_shared_fixture_to_the_same_signal() {
        let mut kinds = std::collections::HashSet::new();
        for text in FIXTURES {
            let file: Value = serde_json::from_str(text).expect("fixture");
            for case in file["cases"].as_array().expect("cases") {
                let expected = MailSignal::parse(case["input"].as_object().expect("input"))
                    .unwrap_or_else(|| panic!("input of {}", case["name"]));
                let fcm = MailSignal::parse(case["fcm"]["data"].as_object().expect("data"));
                assert_eq!(fcm.as_ref(), Some(&expected), "fcm {}", case["name"]);
                for key in ["apns", "apnsWithGmailFiltering"] {
                    let Some(payload) = case.get(key).map(|request| &request["payload"]) else {
                        continue;
                    };
                    let apns =
                        fields_from_apns(payload).and_then(|fields| MailSignal::parse(&fields));
                    assert_eq!(apns.as_ref(), Some(&expected), "{key} {}", case["name"]);
                }
                kinds.insert(expected.kind());
            }
        }
        assert_eq!(kinds.len(), 8);
    }

    #[test]
    fn unknown_and_incomplete_payloads_are_not_signals() {
        for fields in [
            serde_json::json!({}),
            serde_json::json!({ "kind": "future-kind", "mailbox": "m" }),
            serde_json::json!({ "kind": "gmail-changed" }),
            serde_json::json!({ "kind": "subscription-action", "mailbox": "m", "action": "resync" }),
            serde_json::json!({ "kind": "sealed-envelope", "envelope": "{}" }),
        ] {
            assert_eq!(
                MailSignal::parse(fields.as_object().unwrap()),
                None,
                "{fields}"
            );
        }
    }
}
