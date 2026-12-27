/// Advertised in `GetCapabilities` by a daemon that serves `Mail` and `SubscribeMail`.
pub const MAIL_CAPABILITY: &str = "mailV1";
/// Advertised to a mail owner by a computer that takes over scheduled sends.
pub const MAIL_SCHEDULE_HANDOFF_CAPABILITY: &str = "mailScheduleHandoffV1";

/// Read-only readiness state of the daemon-owned mail store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailStatus {
    /// True once `<data>/mail/mail.db` exists on disk (or the store is already open).
    pub configured: bool,
    /// True once the store is open and sync/scheduler workers are running.
    pub opened: bool,
}

/// The idempotency key of a call that sends mail (`SendEmail`, `CallBackend` `SendEmail` /
/// `AgentSendEmail`): a digest of the method and its exact arguments. `None` for every other
/// method.
///
/// A client gives a mail method `MAIL_REQUEST_TIMEOUT` (120 s) and reports an ambiguous
/// delivery when it runs out, while the daemon keeps sending; the user's retry carries the
/// same arguments, so it joins the running send or gets the delivered send's answer instead
/// of sending a second copy.
pub fn send_dedupe_key(method: &str, args: &serde_json::Value) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let sends = match method {
        "SendEmail" => true,
        "CallBackend" => matches!(
            args.get(0).and_then(serde_json::Value::as_str),
            Some("SendEmail" | "AgentSendEmail")
        ),
        _ => false,
    };
    if !sends {
        return None;
    }
    let mut digest = Sha256::new();
    digest.update(method.as_bytes());
    digest.update([0u8]);
    digest.update(serde_json::to_vec(args).unwrap_or_default());
    Some(digest.finalize().into())
}
