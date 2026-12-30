//! An owner reply in the thread of a session-watch notice is that pane's answer, whatever
//! platform carried the notice: the reply goes to the session the notice came from and the
//! outcome is posted back where the owner wrote it.

use sqlx::SqlitePool;

/// The one pending notice the owner replied to: `channel` + `message_id` is where the notice
/// was posted, so the answer can name the pane and report back in the same place.
///
/// A reply in a conversation other people read (`private` false) never answers a notice that
/// carries an approval: it is told to answer in the app or the DM, and the prompt stays open.
/// A notice without one, an ordinary question, is answered where it was asked.
///
/// Returns whether the message was a notice reply, in which case no agent turn runs.
pub async fn deliver_watch_reply(
    control: &dyn crate::agent_control::AgentControl,
    pool: &SqlitePool,
    platform: &str,
    channel: &str,
    message_id: &str,
    text: &str,
    private: bool,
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
    if !private && binding.prompt_id.is_some() {
        let reply = crate::chat::notice::answer_in_app_or_dm();
        post_reply(platform, channel, message_id, &reply).await;
        return true;
    }
    let (Some(machine), Some(session_id)) = (binding.machine.clone(), binding.session_id.clone())
    else {
        let reply = missing_session_reply();
        post_reply(platform, channel, message_id, &reply).await;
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
        binding.screen_revision.as_deref(),
        Some(&binding.options),
    )
    .await;
    let reply = match answered {
        Ok(_) => answered_reply(&machine, &session_id),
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
                Ok(_) => sent_as_message_reply(&machine, &session_id),
                Err(error) => delivery_error_reply(&error.to_string()),
            }
        }
        Err(error) => click_failure_reply(&error.to_string()),
    };
    post_reply(platform, channel, message_id, &reply).await;
    true
}

fn missing_session_reply() -> String {
    crate::locale::text(
        "이 알림에는 세션이 기록되어 있지 않아 답을 전달하지 못했습니다.",
        "Could not deliver the reply because this notice has no recorded session.",
    )
}

fn answered_reply(machine: &str, session_id: &str) -> String {
    crate::locale::text(
        &format!("답을 {machine} · {session_id} 세션에 전달했습니다."),
        &format!("Delivered your reply to {machine} · {session_id}."),
    )
}

fn sent_as_message_reply(machine: &str, session_id: &str) -> String {
    crate::locale::text(
        &format!("대기 중인 질문이 없어 {machine} · {session_id} 세션에 메시지로 전달했습니다."),
        &format!(
            "No pending question remained, so your reply was sent as a message to {machine} · {session_id}."
        ),
    )
}

fn delivery_error_reply(message: &str) -> String {
    crate::locale::text(
        &format!("답을 전달하지 못했습니다: {message}"),
        &format!("Could not deliver the reply: {message}"),
    )
}

fn click_failure_reply(message: &str) -> String {
    match crate::chat::approval::click_failure_kind(message) {
        crate::chat::approval::ClickFailure::AlreadyAnswered => crate::locale::text(
            "이미 답한 질문입니다.",
            "This question has already been answered.",
        ),
        crate::chat::approval::ClickFailure::InFlight => crate::locale::text(
            "이전 답변이 아직 처리 중입니다. 잠시 후 다시 보내 주세요.",
            "A previous reply is still being processed. Please try again shortly.",
        ),
        crate::chat::approval::ClickFailure::Stale => crate::locale::text(
            "화면이 바뀌어 답을 전달하지 못했습니다. 세션에서 직접 확인해 주세요.",
            "The screen changed before the reply could be delivered. Please check the session directly.",
        ),
        crate::chat::approval::ClickFailure::Other => delivery_error_reply(message),
    }
}

/// Posts one reply where the owner wrote it: in the notice's thread on Slack, and as a reply to
/// the notice's own message on Discord and Telegram.
async fn post_reply(platform: &str, channel: &str, message_id: &str, text: &str) {
    let Some(adapter) = super::adapter::adapter_for(platform) else {
        tracing::warn!(platform, "no messenger can post a notice reply here");
        return;
    };
    if let Err(error) = adapter.reply(channel, message_id, text).await {
        tracing::warn!(%error, platform, "notice reply was not posted");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locale::OwnerLocale;

    #[test]
    fn watch_replies_follow_owner_locale() {
        assert!(missing_session_reply().contains("세션이 기록되어 있지 않아"));
        assert!(answered_reply("mac", "s-1").contains("전달했습니다"));
        assert!(sent_as_message_reply("mac", "s-1").contains("메시지로 전달했습니다"));
        assert!(click_failure_reply("already answered").contains("이미 답한 질문입니다"));
        assert!(click_failure_reply("already in flight").contains("아직 처리 중입니다"));
        assert!(click_failure_reply("screen changed").contains("화면이 바뀌어"));
        assert!(click_failure_reply("boom").contains("답을 전달하지 못했습니다: boom"));

        crate::locale::with(OwnerLocale::english_utc(), || {
            for reply in [
                missing_session_reply(),
                answered_reply("mac", "s-1"),
                sent_as_message_reply("mac", "s-1"),
                click_failure_reply("already answered"),
                click_failure_reply("already in flight"),
                click_failure_reply("screen changed"),
                click_failure_reply("boom"),
            ] {
                assert!(
                    !crate::locale::current().is_foreign_prose(&reply),
                    "expected English reply, got: {reply}"
                );
            }
            assert!(answered_reply("mac", "s-1").contains("mac · s-1"));
            assert!(click_failure_reply("already in flight").contains("still being processed"));
            assert!(click_failure_reply("screen changed").contains("screen changed"));
            assert!(click_failure_reply("boom").contains("Could not deliver the reply: boom"));
        });
    }
}
