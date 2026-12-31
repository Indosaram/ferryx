//! Fans the engine's one event channel out to the webview's subscriptions, in order.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use ferryx_mail::host::MailEvent;
use tokio::sync::broadcast::{error::RecvError, Receiver};

/// Delivers one event; `false` drops the subscription.
pub type Sink = Box<dyn Fn(&MailEvent) -> bool + Send>;
type NewMailListener = Box<dyn Fn(&MailEvent) + Send>;

#[derive(Default)]
struct Inner {
    next: u64,
    sinks: BTreeMap<u64, Sink>,
    /// The last reachability of each account: a screen opened while offline missed the event.
    connections: BTreeMap<String, bool>,
    /// Hears every new message natively, whichever page is loaded.
    new_mail: Option<NewMailListener>,
}

#[derive(Default)]
pub struct EventHub {
    inner: Mutex<Inner>,
}

impl EventHub {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Adds a subscription, first telling it which accounts are known to be (un)reachable.
    pub fn subscribe(&self, sink: Sink) -> u64 {
        let mut inner = self.lock();
        for (account_id, connected) in &inner.connections {
            sink(&MailEvent::Connection {
                account_id: account_id.clone(),
                connected: *connected,
            });
        }
        inner.next += 1;
        let id = inner.next;
        inner.sinks.insert(id, sink);
        id
    }

    /// Nothing is delivered to `id` after this returns.
    pub fn unsubscribe(&self, id: u64) {
        self.lock().sinks.remove(&id);
    }

    /// Hands every new message to `tap` too. It must not block, and [`Self::clear`] keeps it.
    pub fn tap_new_mail(&self, tap: impl Fn(&MailEvent) + Send + 'static) {
        self.lock().new_mail = Some(Box::new(tap));
    }

    /// Drops every subscription: the page that made them is gone.
    pub fn clear(&self) {
        self.lock().sinks.clear();
    }

    pub fn publish(&self, event: &MailEvent) {
        let mut inner = self.lock();
        if let MailEvent::Connection {
            account_id,
            connected,
        } = event
        {
            inner.connections.insert(account_id.clone(), *connected);
        }
        if let (MailEvent::NewMail { .. }, Some(tap)) = (event, &inner.new_mail) {
            tap(event);
        }
        inner.sinks.retain(|_, sink| sink(event));
    }

    /// Publishes everything `events` carries until the engine drops its sender.
    pub async fn pump(self: Arc<Self>, mut events: Receiver<MailEvent>) {
        loop {
            match events.recv().await {
                Ok(event) => self.publish(&event),
                // Events were lost: have the screens read the store again.
                Err(RecvError::Lagged(_)) => self.publish(&MailEvent::AccountsChanged {
                    account_id: String::new(),
                }),
                Err(RecvError::Closed) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(id: &str) -> MailEvent {
        MailEvent::AccountsChanged {
            account_id: id.into(),
        }
    }

    fn recorder(log: &Arc<Mutex<Vec<String>>>) -> Sink {
        let log = Arc::clone(log);
        Box::new(move |event| {
            log.lock()
                .unwrap()
                .push(serde_json::to_string(event).unwrap());
            true
        })
    }

    #[tokio::test]
    async fn events_arrive_in_order_until_unsubscribed() {
        let hub = Arc::new(EventHub::default());
        let log = Arc::new(Mutex::new(Vec::new()));
        let id = hub.subscribe(recorder(&log));
        let (sender, receiver) = tokio::sync::broadcast::channel(8);
        for account in ["a", "b", "c"] {
            sender.send(changed(account)).unwrap();
        }
        drop(sender);
        Arc::clone(&hub).pump(receiver).await;
        let expected: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|a| serde_json::to_string(&changed(a)).unwrap())
            .collect();
        assert_eq!(*log.lock().unwrap(), expected);

        hub.unsubscribe(id);
        hub.publish(&changed("d"));
        assert_eq!(log.lock().unwrap().len(), 3);
    }

    #[test]
    fn a_late_subscriber_learns_the_account_is_offline() {
        let hub = EventHub::default();
        hub.publish(&MailEvent::Connection {
            account_id: "a".into(),
            connected: false,
        });
        let log = Arc::new(Mutex::new(Vec::new()));
        hub.subscribe(recorder(&log));
        assert_eq!(log.lock().unwrap().len(), 1);
        assert!(log.lock().unwrap()[0].contains("\"connected\":false"));
        hub.clear();
        hub.publish(&changed("b"));
        assert_eq!(log.lock().unwrap().len(), 1);
    }
}
