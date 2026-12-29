use super::{PresenceError, PresenceMethod};
use block2::RcBlock;
use objc2::runtime::Bool;
use objc2_foundation::{NSError, NSString};
use objc2_local_authentication::{LAContext, LAError, LAPolicy};
use std::sync::mpsc;
use std::time::Duration;

pub(super) fn confirm(reason: &str, timeout: Duration) -> Result<PresenceMethod, PresenceError> {
    // SAFETY: FFI contract (category 8): LAContext supports new on macOS;
    // the generated binding returns an owning Retained, kept through completion.
    let context = unsafe { LAContext::new() };
    let policy = LAPolicy::DeviceOwnerAuthentication;
    // SAFETY: FFI contract: this context is live and the policy is documented.
    unsafe { context.canEvaluatePolicy_error(policy) }
        .map_err(|error| PresenceError::Unavailable(error.localizedDescription().to_string()))?;
    let (sender, receiver) = mpsc::sync_channel(1);
    let reply = RcBlock::new(move |success: Bool, error: *mut NSError| {
        let outcome = if success.as_bool() {
            Ok(PresenceMethod::LocalAuthentication)
        } else {
            // SAFETY: FFI contract (categories 3, 8): LAContext supplies either
            // null or a live NSError for the callback's duration; never retained.
            match unsafe { error.as_ref() } {
                Some(error) => match LAError(error.code()) {
                    LAError::AuthenticationFailed
                    | LAError::UserCancel
                    | LAError::UserFallback
                    | LAError::SystemCancel
                    | LAError::AppCancel => Err(PresenceError::Denied),
                    LAError::PasscodeNotSet
                    | LAError::BiometryNotAvailable
                    | LAError::BiometryNotEnrolled
                    | LAError::NotInteractive => Err(PresenceError::Unavailable(
                        error.localizedDescription().to_string(),
                    )),
                    _ => Err(PresenceError::Failed(
                        error.localizedDescription().to_string(),
                    )),
                },
                None => Err(PresenceError::Failed(
                    "authentication returned no error".into(),
                )),
            }
        };
        // LAContext calls reply once; a timed-out receiver no longer consumes it.
        match sender.try_send(outcome) {
            Ok(()) | Err(mpsc::TrySendError::Disconnected(_) | mpsc::TrySendError::Full(_)) => {}
        }
    });
    let reason = NSString::from_str(reason);
    // SAFETY: Library contract (category 13): reply captures only a Send+Sync
    // SyncSender; reason is nonempty (checked at the Presence boundary).
    // LAContext copies the block and context stays retained until invalidation.
    unsafe { context.evaluatePolicy_localizedReason_reply(policy, &reason, &reply) };
    let outcome = match receiver.recv_timeout(timeout) {
        Ok(outcome) => outcome,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(PresenceError::Timeout),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(PresenceError::Failed(
            "authentication callback disconnected".into(),
        )),
    };
    // SAFETY: FFI contract: context remains retained; invalidate cancels pending UI.
    unsafe { context.invalidate() };
    outcome
}
