//! Signs in the messenger that the supervisor works on a message, as omo showed them: the typing
//! action while the message's turn runs (Telegram, Discord) and, on Slack, the owner's status
//! message on long turns (`turn_status`). They follow the stored message on the route,
//! so a queued message shows nothing until its turn starts and every sign ends when it settles.
use std::sync::Arc;
use std::time::Duration;

use crate::supervisor::messages::{Accepted, MessageState, Messages};

use super::session::SessionKey;

/// How often the typing action is sent again; messengers drop it after about five seconds.
pub const TYPING_EVERY: Duration = Duration::from_secs(4);

/// Where a followed message stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Stored and waiting for its turn.
    Waiting,
    /// Its turn runs in the pane.
    Working,
    /// It settled in this state.
    Settled(MessageState),
    /// It cannot be read any more.
    Gone,
}

/// Reads one message on the route at a steady pace.
pub struct Watch {
    route: Arc<Messages>,
    request_id: String,
    every: Duration,
    started: bool,
}

impl Watch {
    pub fn new(route: Arc<Messages>, request_id: &str, every: Duration) -> Self {
        Self {
            route,
            request_id: request_id.to_owned(),
            every,
            started: false,
        }
    }

    /// Where the message stands now; every call after the first waits `every` first.
    pub async fn next(&mut self) -> Step {
        if std::mem::replace(&mut self.started, true) {
            tokio::time::sleep(self.every).await;
        }
        match self.route.message(&self.request_id).await {
            Ok(Some(message)) => step(message.state),
            Ok(None) => Step::Gone,
            Err(error) => {
                tracing::debug!(%error, request_id = %self.request_id, "a followed message was not read");
                Step::Gone
            }
        }
    }
}

fn step(state: MessageState) -> Step {
    match state {
        MessageState::Accepted => Step::Waiting,
        MessageState::Handed | MessageState::Typed => Step::Working,
        settled => Step::Settled(settled),
    }
}

/// Shows the typing action in `reply`'s chat while the turn of the message the route just took
/// runs, when its messenger has one. A message the route already had shows nothing again.
pub fn show_typing(route: &Arc<Messages>, accepted: &Accepted, reply: &SessionKey) {
    if accepted.repeated {
        return;
    }
    let Some(messenger) = super::adapter::adapter_for(&reply.platform) else {
        return;
    };
    if !messenger.capabilities().typing {
        return;
    }
    let mut watch = Watch::new(Arc::clone(route), &accepted.request_id, TYPING_EVERY);
    let chat = reply.channel_id.clone();
    crate::running_bot::spawn(async move {
        loop {
            match watch.next().await {
                Step::Waiting => {}
                Step::Working => {
                    if let Err(error) = messenger.typing(&chat).await {
                        tracing::debug!(%error, "the typing indicator was not shown");
                    }
                }
                Step::Settled(_) | Step::Gone => return,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_handed_or_typed_message_is_at_work() {
        assert_eq!(step(MessageState::Accepted), Step::Waiting);
        assert_eq!(step(MessageState::Handed), Step::Working);
        assert_eq!(step(MessageState::Typed), Step::Working);
        for settled in [
            MessageState::Finished,
            MessageState::Failed,
            MessageState::Uncertain,
            MessageState::Cancelled,
        ] {
            assert_eq!(step(settled), Step::Settled(settled));
        }
    }
}
