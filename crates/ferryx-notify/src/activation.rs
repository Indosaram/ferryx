//! Click-activation routing queue.
//!
//! When the user clicks a delivered OS notification, the platform callback runs
//! on an arbitrary thread (a background GCD queue on macOS, a dedicated waiter
//! thread/task on Windows/Linux). That thread cannot touch the WebView, so it
//! validates the canonical [`ferryx_notify::NavigationTarget`] and hands it to
//! [`NotificationActivations`], which forwards immediately to the installed wake
//! sink (`DesktopNotificationActor::handle_os_click`) or buffers early clicks
//! until the sink is installed at app setup.

use crate::notification_model::NotificationTarget;
use crate::NavigationTarget;
use parking_lot::Mutex;
use std::sync::Arc;

/// Thread-safe, app-managed bridge from OS click callbacks to `DesktopNotificationActor`.
#[derive(Default)]
pub struct NotificationActivations {
    pending: Mutex<Vec<NavigationTarget>>,
    wake: Mutex<Option<Arc<dyn Fn(NavigationTarget) + Send + Sync>>>,
}

impl NotificationActivations {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install the wake sink (`actor.handle_os_click`) and flush any clicks that
    /// landed before setup completed.
    pub fn set_wake_sink(&self, wake: Arc<dyn Fn(NavigationTarget) + Send + Sync>) {
        let early = {
            let mut sink = self.wake.lock();
            *sink = Some(Arc::clone(&wake));
            std::mem::take(&mut *self.pending.lock())
        };
        for target in early {
            wake(target);
        }
    }

    /// Enqueue a click target and forward immediately when the wake sink is live.
    /// Safe from any thread; lock is never held across the external callback.
    pub fn push(&self, target: NavigationTarget) {
        let wake = self.wake.lock().clone();
        if let Some(wake) = wake {
            wake(target);
        } else {
            self.pending.lock().push(target);
        }
    }

    /// Atomically take any buffered early targets, leaving the queue empty.
    pub fn drain(&self) -> Vec<NavigationTarget> {
        std::mem::take(&mut *self.pending.lock())
    }

    /// Pending count without draining. Test-only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn len(&self) -> usize {
        self.pending.lock().len()
    }

    /// Whether there are no pending activations. Test-only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_empty(&self) -> bool {
        self.pending.lock().is_empty()
    }
}

/// Whether a platform click callback is the user activating the notification
/// body (default action) or merely dismissing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationAction {
    Default,
    Dismiss,
}

/// Validate that a [`NavigationTarget`] names a non-empty routable destination.
pub fn is_valid_navigation_target(target: &NavigationTarget) -> bool {
    match target {
        NavigationTarget::Session {
            host_id,
            backend_session_id,
            ..
        } => !host_id.trim().is_empty() && !backend_session_id.trim().is_empty(),
        NavigationTarget::Mail {
            account_id,
            email_id,
        } => !account_id.trim().is_empty() && !email_id.trim().is_empty(),
        NavigationTarget::BrowserApproval { approval_id, .. } => !approval_id.trim().is_empty(),
        NavigationTarget::SupervisorChat { thread_id } => !thread_id.trim().is_empty(),
        NavigationTarget::SupervisorDecision {
            session_ref,
            prompt_id,
        } => !session_ref.trim().is_empty() && !prompt_id.trim().is_empty(),
    }
}

/// Parse canonical [`NavigationTarget`] JSON (or legacy [`NotificationTarget`] JSON).
pub fn parse_navigation_target(raw: &str) -> Option<NavigationTarget> {
    if let Ok(target) = serde_json::from_str::<NavigationTarget>(raw) {
        return is_valid_navigation_target(&target).then_some(target);
    }
    if let Ok(legacy) = serde_json::from_str::<NotificationTarget>(raw) {
        if !legacy.is_valid() {
            return None;
        }
        return Some(match legacy.mail {
            Some(mail) => NavigationTarget::Mail {
                account_id: mail.account_id,
                email_id: mail.email_id,
            },
            None => NavigationTarget::Session {
                host_id: "local".to_string(),
                backend_session_id: legacy.session_id,
                workspace_hint: Some(legacy.workspace_id).filter(|s| !s.trim().is_empty()),
            },
        });
    }
    None
}

/// Decode a click payload and route its target when activation is warranted.
pub fn route_activation(
    queue: &NotificationActivations,
    action: ActivationAction,
    target_json: Option<&str>,
) -> bool {
    if action != ActivationAction::Default {
        return false;
    }
    let Some(raw) = target_json else {
        return false;
    };
    let Some(target) = parse_navigation_target(raw) else {
        return false;
    };
    queue.push(target);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_target(session: &str) -> NavigationTarget {
        NavigationTarget::Session {
            host_id: "local".into(),
            backend_session_id: session.into(),
            workspace_hint: Some("ws".into()),
        }
    }

    #[test]
    fn drain_returns_buffered_targets_in_order_then_empties() {
        let queue = NotificationActivations::new();
        queue.push(session_target("a"));
        queue.push(session_target("b"));

        let drained = queue.drain();
        assert_eq!(drained, vec![session_target("a"), session_target("b")]);
        assert!(queue.drain().is_empty());
    }

    #[test]
    fn wake_sink_receives_buffered_and_live_targets() {
        let queue = NotificationActivations::new();
        queue.push(session_target("early"));

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        queue.set_wake_sink(Arc::new(move |target| {
            seen_clone.lock().push(target);
        }));

        queue.push(session_target("live"));
        assert_eq!(
            *seen.lock(),
            vec![session_target("early"), session_target("live")]
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn route_default_action_with_canonical_target_enqueues() {
        let queue = NotificationActivations::new();
        let json = serde_json::to_string(&session_target("bk-3")).unwrap();
        assert!(route_activation(
            &queue,
            ActivationAction::Default,
            Some(&json)
        ));
        assert_eq!(queue.drain(), vec![session_target("bk-3")]);
    }

    #[test]
    fn route_dismiss_action_never_enqueues() {
        let queue = NotificationActivations::new();
        let json = serde_json::to_string(&session_target("bk-3")).unwrap();
        assert!(!route_activation(
            &queue,
            ActivationAction::Dismiss,
            Some(&json)
        ));
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn route_drops_missing_and_malformed_target() {
        let queue = NotificationActivations::new();
        assert!(!route_activation(&queue, ActivationAction::Default, None));
        assert!(!route_activation(
            &queue,
            ActivationAction::Default,
            Some("not json")
        ));
        assert!(!route_activation(
            &queue,
            ActivationAction::Default,
            Some(r#"{"type":"session","hostId":"local","backendSessionId":""}"#)
        ));
        assert!(!route_activation(
            &queue,
            ActivationAction::Default,
            Some(r#"{"type":"mail","accountId":"","emailId":""}"#)
        ));
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn route_default_action_with_mail_and_browser_approval_targets() {
        let queue = NotificationActivations::new();
        let mail_json = r#"{"type":"mail","accountId":"acc-1","emailId":"msg-9"}"#;
        let appr_json = r#"{"type":"browserApproval","approvalId":"appr-7"}"#;
        assert!(route_activation(
            &queue,
            ActivationAction::Default,
            Some(mail_json)
        ));
        assert!(route_activation(
            &queue,
            ActivationAction::Default,
            Some(appr_json)
        ));
        let drained = queue.drain();
        assert_eq!(
            drained,
            vec![
                NavigationTarget::Mail {
                    account_id: "acc-1".into(),
                    email_id: "msg-9".into(),
                },
                NavigationTarget::BrowserApproval {
                    approval_id: "appr-7".into(),
                    browser_id: None,
                },
            ]
        );
    }
}
