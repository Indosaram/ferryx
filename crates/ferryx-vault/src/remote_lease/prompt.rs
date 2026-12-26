//! Per-lease prompt text for the OS presence confirmation.
//!
//! `owner_reveal` asks the owner to confirm a bare "reveal vault item", which names neither the
//! program nor the secret's scope. The text is a keyferryx literal, so it cannot be rewritten from
//! here; instead the master records what the decision actually covers and the presence wrapper
//! appends it. The slot is thread-local because `owner_reveal` runs on one blocking worker and
//! confirms presence on that same thread, so two concurrent leases cannot read each other's text.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::presence::{Presence, PresenceError, PresenceMethod};

thread_local! {
    static LEASE_PROMPT: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub fn with_lease_prompt<T>(text: String, operation: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            LEASE_PROMPT.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }
    LEASE_PROMPT.with(|slot| {
        *slot.borrow_mut() = Some(text);
    });
    let _clear = Clear;
    operation()
}

#[must_use]
pub fn current_lease_prompt() -> Option<String> {
    LEASE_PROMPT.with(|slot| slot.borrow().clone())
}

pub struct ContextualPresence(Arc<dyn Presence>);

impl ContextualPresence {
    #[must_use]
    pub fn new(inner: Arc<dyn Presence>) -> Self {
        Self(inner)
    }
}

impl Presence for ContextualPresence {
    fn confirm(&self, reason: &str, timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        match current_lease_prompt() {
            Some(detail) => self.0.confirm(&format!("{reason}\n{detail}"), timeout),
            None => self.0.confirm(reason, timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{current_lease_prompt, with_lease_prompt};

    #[test]
    fn a_lease_prompt_is_visible_only_inside_its_operation() {
        assert!(current_lease_prompt().is_none());
        let seen = with_lease_prompt("pin deploy -> item a".to_owned(), current_lease_prompt);
        assert_eq!(seen.as_deref(), Some("pin deploy -> item a"));
        assert!(
            current_lease_prompt().is_none(),
            "the detail must not outlive the operation it describes"
        );
    }
}
