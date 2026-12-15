use super::*;

/// Posts a Slack obligation's holding line into its own channel/thread.
pub struct SlackObligationNotifier;

/// What settling one owner answer left the obligation in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerDelivery {
    /// The reply answered the owner (delivered, or an explicit silence): the obligation closed.
    Answered(crate::chat::slack_turn::PostOutcome),
    /// Nothing reached the owner after the one retry: the obligation stays open and uncertain.
    Unanswered,
}

/// One owner answer the supervisor is posting: where it goes and what it says.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OwnerAnswer<'a> {
    pub channel: &'a str,
    pub thread: Option<&'a str>,
    pub text: &'a str,
}

/// Posts one owner answer and settles its obligation: a delivered reply and an explicit
/// silence both close it (the owner was answered either way), while a missing token or a Slack
/// rejection is retried once and then recorded as an uncertain delivery, so the obligation
/// stays open and health says the owner may not have been told.
pub(crate) async fn settle_owner_delivery(
    pool: &SqlitePool,
    source_message_id: &str,
    answer: OwnerAnswer<'_>,
) -> OwnerDelivery {
    use crate::chat::slack_turn::post_checked;
    use crate::supervisor::obligations::{mark_answered, mark_delivery_uncertain};
    let mut last_error = String::new();
    for _ in 0..2 {
        let posted = post_checked(answer.channel, answer.thread, answer.text);
        match crate::outbound_rate::keep(posted).await {
            Ok(outcome) => {
                if outcome.answered_owner() {
                    if let Err(error) = mark_answered(pool, "slack", source_message_id).await {
                        tracing::error!(%error, "delivered owner answer was not marked answered");
                    }
                    return OwnerDelivery::Answered(outcome);
                }
                last_error = "Slack has no bot token, so nothing was sent".to_owned();
            }
            Err(error) => {
                tracing::warn!(%error, "owner answer delivery failed; retrying once");
                last_error = error.to_string();
            }
        }
    }
    if let Err(error) = mark_delivery_uncertain(pool, "slack", source_message_id, &last_error).await {
        tracing::error!(%error, "uncertain owner answer was not recorded");
    }
    tracing::error!(error = %last_error, "owner answer delivery failed after retry");
    OwnerDelivery::Unanswered
}

#[async_trait]
impl crate::supervisor::obligations::ObligationNotifier for SlackObligationNotifier {
    async fn send_holding(
        &self,
        obligation: &crate::supervisor::obligations::Obligation,
        text: &str,
    ) -> crate::error::Result<bool> {
        let Some(channel) = obligation.channel_id.as_deref() else { return Ok(false) };
        let outcome =
            crate::outbound_rate::keep(super::slack_turn::post_checked(
                channel,
                obligation.thread_id.as_deref(),
                text,
            ))
            .await?;
        Ok(outcome.answered_owner())
    }
}
