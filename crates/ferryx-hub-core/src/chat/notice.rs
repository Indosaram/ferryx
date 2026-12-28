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
