//! The last owner check before a claimed dispatch is typed.
//!
//! A local PTY delivery may wait up to the pane-ready bound after its claim was confirmed
//! ([`super::confirm_claim_before_transmit`]). An owner pause, cancel or correction that
//! commits during that wait must still stop the bytes. Every owner hold and correction that
//! commits while a dispatch of the goal is `claimed` revokes that request here (before its
//! transaction commits; a revoke whose commit then fails only refuses a send, it never
//! allows one), and the transport asks [`Revocations::check_before_typing`] synchronously inside the
//! pane's input step, right before the first byte. A revoked request is refused with a
//! pre-write code, so nothing is typed and the dispatcher releases the claim.
//!
//! The fence lives in this process and in one hub generation: the daemon that owns the hub is
//! also the one that types into its local panes, and each generation owns its own
//! [`Revocations`] (held by its [`super::runtime::SupervisorRuntime`]), so a revocation of an
//! earlier generation never refuses, and never outlives into, a later one. A paired host waits
//! for readiness on its own side and is not fenced by this check; the daemon re-reads the claim
//! from the store right before it sends to one instead.
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Why a claimed send was refused right before typing: an owner hold or correction landed
/// after its claim.
pub const SEND_REVOKED: &str = "SEND_REVOKED";

/// The requests one hub generation revoked after their claim.
#[derive(Default)]
pub struct Revocations(Mutex<HashSet<String>>);

impl Revocations {
    fn set(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Revokes every request in `request_ids`: none of them may be typed from now on. Owner
    /// holds, corrections and lane pauses call it inside their write transaction.
    pub fn revoke<I, S>(&self, request_ids: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut set = self.set();
        for request_id in request_ids {
            set.insert(request_id.into());
        }
    }

    /// `Err(SEND_REVOKED)` when an owner hold or correction revoked `request_id` after it was
    /// claimed. Synchronous on purpose: transports call it inside the pane's input step.
    pub fn check_before_typing(&self, request_id: &str) -> Result<(), &'static str> {
        if self.set().contains(request_id) {
            Err(SEND_REVOKED)
        } else {
            Ok(())
        }
    }

    /// Drops the fence entry of a request whose delivery is over (sent, refused or released).
    pub fn forget(&self, request_id: &str) {
        self.set().remove(request_id);
    }

    /// A typing fence for one delivery that only refuses before the first byte. The input step
    /// asks it right before the first write and again before Enter; once the first ask passes,
    /// bytes are in the composer, and withholding Enter would only leave the instruction typed
    /// with an unknown outcome. So after the first `Ok` every later ask is `Ok`.
    pub fn one_shot_fence(
        self: Arc<Self>,
        request_id: impl Into<String>,
    ) -> impl Fn() -> Result<(), &'static str> + Send + Sync {
        let request_id = request_id.into();
        let passed = std::sync::atomic::AtomicBool::new(false);
        move || {
            if passed.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            self.check_before_typing(&request_id)?;
            passed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_one_shot_fence_refuses_only_before_the_first_byte() {
        let revocations = Arc::new(Revocations::default());
        revocations.revoke(["fence-early"]);
        let early = Arc::clone(&revocations).one_shot_fence("fence-early");
        assert_eq!(early(), Err(SEND_REVOKED));
        assert_eq!(
            early(),
            Err(SEND_REVOKED),
            "still refused: nothing was typed"
        );
        revocations.forget("fence-early");

        let late = Arc::clone(&revocations).one_shot_fence("fence-late");
        assert_eq!(late(), Ok(()), "the first byte is allowed");
        revocations.revoke(["fence-late"]);
        assert_eq!(late(), Ok(()), "once typed, Enter is never withheld");
        assert_eq!(
            revocations.check_before_typing("fence-late"),
            Err(SEND_REVOKED)
        );
        revocations.forget("fence-late");
        assert_eq!(revocations.check_before_typing("fence-late"), Ok(()));
    }

    #[test]
    fn another_fence_never_sees_these_revocations() {
        let first = Revocations::default();
        first.revoke(["sv-goal-r1-d1"]);
        assert_eq!(
            first.check_before_typing("sv-goal-r1-d1"),
            Err(SEND_REVOKED)
        );
        assert_eq!(
            Revocations::default().check_before_typing("sv-goal-r1-d1"),
            Ok(())
        );
    }
}
