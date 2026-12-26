//! The only eight payloads the relay sends to a phone, and their provider encodings. No variant
//! can carry a provider name, address, sender or subject. `fixtures/` pins the wire form for
//! both this crate and the phone.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::apns::ApnsRequest;

const DAY_SECS: u64 = 24 * 60 * 60;
const REGISTRATION_SECS: u64 = 10 * 60;
const PULSE_SECS: u64 = 30 * 60;
const ALERT_TITLE: &str = "Ferryx";
const NEW_MAIL_BODY: &str = "새 메일이 있습니다";
const ATTENTION_BODY: &str = "Ferryx를 열어 메일 알림을 확인하세요";

/// What the phone has to do about one mailbox's provider subscription or server watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum SubscriptionAction {
    Reauthorize,
    Recreate,
    Resync { reason: String, state: i64 },
    WatcherLost { reason: String, state: i64 },
}

/// A `push_seal` envelope from the user's own computer, forwarded without being readable here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedMailEnvelope {
    pub v: u8,
    pub grant: String,
    pub id: String,
    pub kind: String,
    pub seq: u64,
    pub structural_key: String,
    pub nonce: String,
    pub ct: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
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
        #[serde(flatten)]
        action: SubscriptionAction,
    },
    RefreshPulse,
    AttentionNotice,
    SealedEnvelope {
        envelope: SealedMailEnvelope,
    },
}

/// How iOS is to treat one signal.
enum Ios {
    Background,
    /// Generic "new mail" alert the notification extension may rewrite or suppress.
    Mutable,
    Visible,
}

impl MailSignal {
    /// How long after the first attempt the signal is still worth delivering.
    pub fn expires_in_secs(&self) -> u64 {
        match self {
            Self::RegistrationNonce { .. } => REGISTRATION_SECS,
            Self::RefreshPulse => PULSE_SECS,
            _ => DAY_SECS,
        }
    }

    /// The APNs collapse ID: mail arrivals collapse to one pending notification per mailbox,
    /// pulses and attention notices to one per device; nothing else may replace another message.
    fn collapse_key<'a>(&self, mailbox_collapse_id: Option<&'a str>) -> Option<&'a str> {
        match self {
            Self::GmailChanged { .. }
            | Self::OutlookArrived { .. }
            | Self::WatchedArrived { .. } => mailbox_collapse_id,
            Self::RefreshPulse => Some("ferryx-mail-pulse"),
            Self::AttentionNotice => Some("ferryx-mail-attention"),
            Self::RegistrationNonce { .. }
            | Self::SubscriptionAction { .. }
            | Self::SealedEnvelope { .. } => None,
        }
    }

    fn android_high_priority(&self) -> bool {
        matches!(
            self,
            Self::GmailChanged { .. }
                | Self::OutlookArrived { .. }
                | Self::WatchedArrived { .. }
                | Self::SealedEnvelope { .. }
                | Self::AttentionNotice
        )
    }

    fn ios(&self, gmail_filtering: bool) -> Ios {
        match self {
            Self::GmailChanged { .. } if gmail_filtering => Ios::Mutable,
            Self::GmailChanged { .. }
            | Self::RegistrationNonce { .. }
            | Self::SubscriptionAction { .. }
            | Self::RefreshPulse => Ios::Background,
            Self::OutlookArrived { .. }
            | Self::WatchedArrived { .. }
            | Self::SealedEnvelope { .. } => Ios::Mutable,
            Self::AttentionNotice => Ios::Visible,
        }
    }

    fn fields(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(map)) => map,
            _ => unreachable!("a MailSignal serializes to an object"),
        }
    }

    /// The APNs request. `expiration` is in Unix seconds.
    pub fn apns_request(
        &self,
        mailbox_collapse_id: Option<&str>,
        gmail_filtering: bool,
        expiration: u64,
    ) -> ApnsRequest {
        let ios = self.ios(gmail_filtering);
        let mut aps = match ios {
            Ios::Background => json!({ "content-available": 1 }),
            Ios::Mutable => json!({
                "alert": { "title": ALERT_TITLE, "body": NEW_MAIL_BODY },
                "sound": "default",
                "mutable-content": 1,
            }),
            Ios::Visible => json!({
                "alert": { "title": ALERT_TITLE, "body": ATTENTION_BODY },
                "sound": "default",
            }),
        };
        // The alert stays visible and mutable; content-available also wakes the app, when iOS
        // allows it, to fetch the message a server watcher saw. The alert key keeps this an
        // "alert" push at priority 10.
        if matches!(self, Self::WatchedArrived { .. }) {
            aps["content-available"] = json!(1);
        }
        let thread_id = match self {
            Self::SealedEnvelope { envelope } if !envelope.structural_key.is_empty() => {
                Some(&envelope.structural_key)
            }
            Self::GmailChanged { mailbox }
            | Self::OutlookArrived { mailbox }
            | Self::WatchedArrived { mailbox }
                if matches!(ios, Ios::Mutable) =>
            {
                Some(mailbox)
            }
            _ => None,
        };
        if let Some(thread_id) = thread_id {
            aps["thread-id"] = json!(thread_id);
        }
        let mut fields = self.fields();
        // The existing notification extension reads a sealed envelope at the top level.
        let envelope = fields.remove("envelope");
        let mut payload = json!({ "aps": aps, "ferryx": fields });
        if let Some(envelope) = envelope {
            payload["envelope"] = envelope;
        }
        let background = matches!(ios, Ios::Background);
        ApnsRequest {
            push_type: if background { "background" } else { "alert" },
            priority: if background { 5 } else { 10 },
            expiration,
            collapse_id: self.collapse_key(mailbox_collapse_id).map(str::to_string),
            body: payload.to_string(),
        }
    }

    /// The FCM v1 `message`, a data message so the app handles every kind itself.
    ///
    /// Mailbox signals carry no collapse key: FCM keeps only four per device and drops the rest
    /// arbitrarily, so one key per mailbox would lose signals. Only the pulse and the attention
    /// notice collapse. FCM stores up to 100 other messages per device and reports an overflow
    /// to the app, which then has to sync every account.
    pub fn fcm_message(&self, device_token: &str, ttl_secs: u64) -> Value {
        // FCM data values must all be strings.
        let mut data: Map<String, Value> = self
            .fields()
            .into_iter()
            .map(|(key, value)| match value {
                Value::String(_) => (key, value),
                other => (key, Value::String(other.to_string())),
            })
            .collect();
        match self {
            // Serialized from the struct so the string's field order is stable.
            Self::SealedEnvelope { envelope } => {
                let text = serde_json::to_string(envelope)
                    .expect("an envelope of strings and integers serializes");
                data.insert("envelope".into(), Value::String(text));
            }
            Self::AttentionNotice => {
                data.insert("title".into(), json!(ALERT_TITLE));
                data.insert("body".into(), json!(ATTENTION_BODY));
            }
            _ => {}
        }
        let mut android = json!({
            "priority": if self.android_high_priority() { "HIGH" } else { "NORMAL" },
            "ttl": format!("{ttl_secs}s"),
        });
        if let Some(key) = self.collapse_key(None) {
            android["collapse_key"] = json!(key);
        }
        json!({ "token": device_token, "data": data, "android": android })
    }
}
