//! Wire event types emitted by the Ferryx mail backend.
//!
//! Kept in a serde-only crate so protocol and daemon-client layers do not pull
//! in SQLCipher, vendored OpenSSL, OpenPGP, IMAP, or SMTP.

/// One backend event, as the mail UI receives it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MailEvent {
    #[serde(rename_all = "camelCase")]
    AccountsChanged { account_id: String },
    #[serde(rename_all = "camelCase")]
    AuthRequired {
        account_id: String,
        provider: String,
        reason: String,
    },
    #[serde(rename_all = "camelCase")]
    AuthRefreshSucceeded { account_id: String },
    /// A browser sign-in ended without signing in: refused, failed, timed out or cancelled.
    /// `state` is the one `beginOAuth` returned.
    #[serde(rename_all = "camelCase")]
    AuthSignInFailed { state: String },
    /// A message newly arrived in an inbox (not a backfilled one). `cursor` orders arrivals
    /// within the account; `epoch` is the folder's UIDVALIDITY generation.
    #[serde(rename_all = "camelCase")]
    NewMail {
        account_id: String,
        email_id: String,
        message_id: String,
        sender: String,
        subject: String,
        /// The Smart Inbox category of the message; empty when the sender did not say.
        #[serde(default)]
        category: String,
        cursor: u64,
        epoch: u64,
    },
    /// A scheduler transition (contract C1). `event` is one of `sendLaterSent`,
    /// `sendLaterFailed`, `sendLaterUncertain`, `reminderTriggered`, `snoozeTriggered`,
    /// `agentSendQueued`, `agentSendSent`, `agentSendCancelled`, `agentSendFailed`.
    #[serde(rename_all = "camelCase")]
    Scheduler {
        event: String,
        item_id: String,
        account_id: Option<String>,
        email_id: Option<String>,
        error: Option<String>,
    },
    /// One account's sync pass: `state` is `started`, `finished` or `error`.
    #[serde(rename_all = "camelCase")]
    Sync {
        account_id: String,
        state: String,
        error: Option<String>,
    },
    /// An offline mutation was dead-lettered: it will never be replayed (contract C1, B5).
    #[serde(rename_all = "camelCase")]
    MutationFailed {
        account_id: String,
        email_ids: Vec<String>,
        op: String,
        error: String,
    },
    /// Whether an account reached its server on its last sync pass: `false` after a pass that
    /// failed on the network, `true` after one that succeeded. Sent on every pass, so a window
    /// that subscribes later learns the state at the next one.
    #[serde(rename_all = "camelCase")]
    Connection { account_id: String, connected: bool },
    /// The account's offline queue changed: `state` is `queued` (an intent could not be
    /// delivered and waits for a later flush) or `flushed` (queued intents left the queue).
    #[serde(rename_all = "camelCase")]
    PendingMutations { account_id: String, state: String },
    /// A calendar sync declined `count` invitations on the owner's behalf.
    #[serde(rename_all = "camelCase")]
    CalendarAutoDeclined { account_id: String, count: u32 },
    /// A queued RSVP organizer reply left the queue: `state` is `drained` (a later flush sent
    /// it) or `failed` (delivery is uncertain, so it is not retried automatically). A reply that
    /// could not be sent at once is reported to its caller (`MAIL_RSVP_REPLY_QUEUED`).
    #[serde(rename_all = "camelCase")]
    RsvpReply {
        account_id: String,
        state: String,
        event_id: String,
        summary: String,
        error: Option<String>,
    },
    /// Total unread inbox message count changed (after sync, read/unread, delete, move, snooze).
    #[serde(rename_all = "camelCase")]
    UnreadChanged { total_unread: u64 },
    /// A recent unread inbox message carried a one-time verification code (subject or backfilled body).
    #[serde(rename_all = "camelCase")]
    OtpDetected {
        account_id: String,
        email_id: String,
        sender: String,
        subject: String,
        code: String,
        expires_at_ms: i64,
    },
    /// Background body-backfill progress: `state` is `started`, `progress`, `completed`, or `error`.
    #[serde(rename_all = "camelCase")]
    Backfill {
        account_id: String,
        state: String,
        completed: u32,
        total: u32,
        error: Option<String>,
    },
    /// SMTP send outbox transition: `state` is `queued`, `flushed`, or `failed`.
    #[serde(rename_all = "camelCase")]
    Outbox {
        account_id: String,
        state: String,
        count: u32,
        error: Option<String>,
    },
    /// EML/MBOX/migration import progress: `state` is `started`, `progress`, `completed`, or `error`.
    #[serde(rename_all = "camelCase")]
    ImportProgress {
        account_id: String,
        state: String,
        processed: u32,
        total: u32,
        imported: u32,
        error: Option<String>,
    },
    /// `mail_behavior_prefs` or a `mail.*` app setting changed, so other windows/shell refresh.
    #[serde(rename_all = "camelCase")]
    BehaviorPrefsChanged,
    /// Mail backend lifecycle transition (`ready`, `stopped`, `failed`).
    #[serde(rename_all = "camelCase")]
    Lifecycle { state: String, generation: u64 },
    /// Streaming AI agent output (`chunk`, `complete`, `error`).
    #[serde(rename_all = "camelCase")]
    AgentStream {
        session_id: String,
        event: String,
        content: Option<String>,
        error: Option<String>,
    },
    /// A first-time sender arrived in Inbox and is waiting for Gatekeeper screening.
    #[serde(rename_all = "camelCase")]
    GatekeeperPending {
        account_id: String,
        sender_email: String,
        sender_name: Option<String>,
        email_id: String,
        subject: String,
        pending_count: u32,
    },
}

pub mod sync;

#[cfg(test)]
mod tests {
    use super::MailEvent;

    #[test]
    fn mail_event_wire_round_trip() {
        let events = [
            MailEvent::AccountsChanged {
                account_id: "acct-1".into(),
            },
            MailEvent::NewMail {
                account_id: "acct-1".into(),
                email_id: "em-1".into(),
                message_id: "<m1@example.com>".into(),
                sender: "alice@example.com".into(),
                subject: "Hello".into(),
                category: "personal".into(),
                cursor: 42,
                epoch: 7,
            },
            MailEvent::BehaviorPrefsChanged,
            MailEvent::GatekeeperPending {
                account_id: "acct-1".into(),
                sender_email: "bob@example.com".into(),
                sender_name: Some("Bob".into()),
                email_id: "em-2".into(),
                subject: "Hi".into(),
                pending_count: 3,
            },
        ];
        for event in events {
            let json = serde_json::to_string(&event).expect("serialize");
            let decoded: MailEvent = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded, event);
        }
        let raw = serde_json::to_value(MailEvent::AccountsChanged {
            account_id: "a1".into(),
        })
        .unwrap();
        assert_eq!(raw["kind"], "accountsChanged");
        assert_eq!(raw["accountId"], "a1");
    }
}
