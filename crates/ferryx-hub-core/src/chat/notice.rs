//! What the hub tells the owner, independent of the messenger that delivers it.

/// A detected prompt a notice can carry as buttons. An answer is checked against
/// `screen_revision`, so a card for a screen that moved on is refused, not misfired.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApprovalCard {
    pub session_id: String,
    pub prompt_id: String,
    pub screen_revision: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub dedupe_key: String,
    pub target: String,
    pub kind: String,
    pub text: String,
    /// The pending prompt behind a question or blocked notice, so the owner can answer it
    /// from the notice. None for a completion or a pane with no detected prompt.
    pub approval: Option<ApprovalCard>,
}

/// Feedback for the clicker: a line replacing the card's buttons, and/or an ephemeral note.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClickReply {
    pub card_line: Option<String>,
    pub ephemeral: Option<String>,
}

/// What an approval says where it is not answered: to a click or a typed answer from a shared
/// channel, and as the pointer a shared channel gets instead of the card. Approvals are answered
/// only in the Ferryx app or the owner's DM.
pub const ANSWER_IN_APP_OR_DM: (&str, &str) = (
    "승인은 공유 채널에서 받지 않습니다. Ferryx 앱이나 DM에서 답해 주세요.",
    "Approvals are not answered in a shared channel. Please answer in the Ferryx app or your DM.",
);

/// [`ANSWER_IN_APP_OR_DM`] in the owner's language.
pub fn answer_in_app_or_dm() -> String {
    crate::locale::text(ANSWER_IN_APP_OR_DM.0, ANSWER_IN_APP_OR_DM.1)
}

/// Whether a Slack interaction payload came from a conversation other people read. Slack names
/// direct messages `D...`; a click that names no channel (the App Home) is the clicker's own view.
pub fn slack_click_shared(payload: &serde_json::Value) -> bool {
    payload
        .pointer("/channel/id")
        .or_else(|| payload.pointer("/container/channel_id"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|channel| !channel.starts_with('D'))
}
