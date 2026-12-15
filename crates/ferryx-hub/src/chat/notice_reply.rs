//! An owner reply in the thread of a session-watch notice is that pane's answer, whatever
//! platform carried the notice: the reply goes to the session the notice came from and the
//! outcome is posted back where the owner wrote it.

use sqlx::SqlitePool;

/// The one pending notice the owner replied to: `channel` + `message_id` is where the notice
/// was posted, so the answer can name the pane and report back in the same place.
///
/// Returns whether the message was a notice reply, in which case no agent turn runs.
pub async fn deliver_watch_reply(
    control: &dyn crate::agent_control::AgentControl,
    pool: &SqlitePool,
    platform: &str,
    channel: &str,
    message_id: &str,
    text: &str,
) -> bool {
    let binding =
        match crate::report_feedback::binding_for_thread(pool, platform, channel, message_id).await
        {
            Ok(Some(binding)) => binding,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(%error, "watch notice binding was not read");
                return false;
            }
        };
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let (Some(machine), Some(session_id)) = (binding.machine.clone(), binding.session_id.clone())
    else {
        post_reply(
            platform,
            channel,
            message_id,
            "이 알림에는 세션이 기록되어 있지 않아 답을 전달하지 못했습니다.",
        )
        .await;
        return true;
    };
    let paired = crate::sessions::live::paired();
    let answered = crate::sessions::live::answer_on(
        control,
        paired.as_deref(),
        &machine,
        &session_id,
        text,
        binding.prompt_id.as_deref(),
    )
    .await;
    let reply = match answered {
        Ok(_) => format!("답을 {machine} · {session_id} 세션에 전달했습니다."),
        // The prompt the notice named is gone (answered, or the agent moved on): the owner's
        // text still belongs to that session, so it is sent as a message instead of dropped.
        Err(error) if error.to_string().contains("no pending question") => {
            match crate::sessions::live::send_on(
                control,
                paired.as_deref(),
                &machine,
                &session_id,
                text,
            )
            .await
            {
                Ok(_) => format!(
                    "대기 중인 질문이 없어 {machine} · {session_id} 세션에 메시지로 전달했습니다."
                ),
                Err(error) => format!("답을 전달하지 못했습니다: {error}"),
            }
        }
        Err(error) => {
            let message = error.to_string();
            match crate::chat::approval::click_failure_kind(&message) {
                crate::chat::approval::ClickFailure::AlreadyAnswered => {
                    "이미 답한 질문입니다.".to_owned()
                }
                crate::chat::approval::ClickFailure::InFlight => {
                    "이전 답변이 아직 처리 중입니다. 잠시 후 다시 보내 주세요.".to_owned()
                }
                crate::chat::approval::ClickFailure::Stale => {
                    "화면이 바뀌어 답을 전달하지 못했습니다. 세션에서 직접 확인해 주세요."
                        .to_owned()
                }
                crate::chat::approval::ClickFailure::Other => {
                    format!("답을 전달하지 못했습니다: {message}")
                }
            }
        }
    };
    post_reply(platform, channel, message_id, &reply).await;
    true
}

/// Posts one reply where the owner wrote it: in the notice's thread on Slack, and as a reply to
/// the notice's own message on Discord and Telegram.
async fn post_reply(platform: &str, channel: &str, message_id: &str, text: &str) {
    if platform.eq_ignore_ascii_case(super::telegram::PLATFORM) {
        if let Err(error) = super::telegram::reply(channel, message_id, text).await {
            tracing::warn!(%error, "telegram notice reply was not posted");
        }
        return;
    }
    if platform.eq_ignore_ascii_case("discord") {
        if let Err(error) = super::discord::reply(channel, message_id, text).await {
            tracing::warn!(%error, "discord notice reply was not posted");
        }
        return;
    }
    if let Err(error) = super::slack::deliver_omo(channel, Some(message_id), text).await {
        tracing::warn!(%error, "slack notice reply was not posted");
    }
}
