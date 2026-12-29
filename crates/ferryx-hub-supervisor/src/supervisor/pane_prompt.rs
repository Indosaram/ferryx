//! The question or approval an agent opened in a supervisor pane during a turn, shown to the
//! conversation the turn came from and answered from a plain reply there (Q-1).
//!
//! One path for every surface: a messenger (Slack, Telegram, Discord), the app, the phone and
//! voice all submit the person's words as a message. [`answer_of`] reads them against the prompt
//! the pane shows ("1", an option's label, "yes"/"no" for two options, free text where the prompt
//! takes it); a match answers that prompt through agent control instead of queueing behind the
//! turn that waits for it.

use crate::agent_control::AgentOp;
use serde_json::{json, Value};

/// The prompt open in a pane, as agent control reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenPrompt {
    pub id: String,
    pub screen_revision: String,
    pub title: Option<String>,
    pub question: String,
    pub options: Vec<String>,
    /// The option that takes free text, when the prompt has one.
    pub custom: Option<u32>,
    /// An approval (a permission to act), which only the owner may give.
    pub approval: bool,
}

impl OpenPrompt {
    /// The prompt in agent control's Read result `{"session": {..., "pending": <ReferencePrompt>,
    /// "screenRevision": ...}}` (ferryx-remote-gateway `agent_control_service`). `Ok(None)`: no
    /// prompt is open. A result that does not have that shape is an error, never "no prompt".
    pub fn of(read: &Value) -> Result<Option<Self>, String> {
        use ferryx_remote_chat::types::{ReferencePrompt, ReferencePromptKind};
        let session = read
            .get("session")
            .ok_or("the read carries no session")?;
        let pending = match session.get("pending") {
            None | Some(Value::Null) => return Ok(None),
            Some(pending) => pending,
        };
        let prompt: ReferencePrompt = serde_json::from_value(pending.clone())
            .map_err(|error| format!("the open prompt has another shape: {error}"))?;
        let screen_revision = session
            .get("screenRevision")
            .and_then(Value::as_str)
            .ok_or("the read carries no screen revision for its open prompt")?
            .to_owned();
        Ok(Some(Self {
            id: prompt.id,
            screen_revision,
            title: Some(prompt.title),
            question: prompt.question,
            options: prompt.options.into_iter().map(|option| option.label).collect(),
            custom: prompt.custom_option_index,
            approval: prompt.kind == ReferencePromptKind::Approval,
        }))
    }

    /// The card a conversation is shown: the question and its numbered options.
    pub fn card(&self) -> String {
        let mut card = match &self.title {
            Some(title) if !title.is_empty() && *title != self.question => {
                format!("{title}: {}", self.question)
            }
            _ => self.question.clone(),
        };
        for (index, option) in self.options.iter().enumerate() {
            card.push_str(&format!("\n{}. {option}", index + 1));
        }
        card.push_str(&crate::locale::text(
            "\n번호나 선택지 이름으로 답해 주세요.",
            "\nAnswer with the number or the option's name.",
        ));
        card
    }
}

/// The answer `text` gives `prompt`: an option by its number or label, "yes"/"no" for a
/// two-option prompt, else free text where the prompt takes it. `None`: it answers nothing.
pub fn answer_of(prompt: &OpenPrompt, text: &str) -> Option<Value> {
    let said = text.trim().trim_end_matches(['.', '!']).trim();
    if said.is_empty() {
        return None;
    }
    let pick = |index: usize| json!({ "optionIndex": index });
    if let Ok(number) = said.parse::<usize>() {
        if (1..=prompt.options.len()).contains(&number) {
            return Some(pick(number - 1));
        }
    }
    if let Some(index) = prompt
        .options
        .iter()
        .position(|option| option.trim().eq_ignore_ascii_case(said))
    {
        return Some(pick(index));
    }
    if prompt.options.len() == 2 {
        let lower = said.to_lowercase();
        if ["yes", "y", "네", "예", "응"].contains(&lower.as_str()) {
            return Some(pick(0));
        }
        if ["no", "n", "아니", "아니요", "아니오"].contains(&lower.as_str()) {
            return Some(pick(1));
        }
    }
    prompt
        .custom
        .map(|_| json!({ "customText": said }))
}

/// The prompt open in `pane` now, read through agent control.
pub async fn read(pane: &str) -> Option<OpenPrompt> {
    let control = super::owner_commands::agent_control()?;
    let read = control
        .execute(
            None,
            AgentOp::Read {
                session_id: pane.to_owned(),
            },
        )
        .await
        .map_err(|error| tracing::warn!(%error, %pane, "a pane's open prompt was not read"))
        .ok()?;
    OpenPrompt::of(&read)
        .map_err(|error| tracing::error!(%error, %pane, "a pane's open prompt could not be read; a reply to it waits as a message"))
        .ok()?
}

/// Answers `prompt` in `pane` with `answer` for the message `request_id`.
pub async fn answer(
    pane: &str,
    prompt: &OpenPrompt,
    answer: Value,
    request_id: &str,
) -> Result<(), String> {
    let control = super::owner_commands::agent_control()
        .ok_or_else(|| "agent control is not running".to_owned())?;
    control
        .execute(
            None,
            AgentOp::Answer {
                session_id: pane.to_owned(),
                prompt_id: prompt.id.clone(),
                screen_revision: prompt.screen_revision.clone(),
                answer,
                request_id: request_id.to_owned(),
            },
        )
        .await
        .map(drop)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pane read the live run showed (sps-iv2 r4, q1.log), as agent control returns it.
    fn choice() -> OpenPrompt {
        OpenPrompt::of(&json!({"session": {
            "screenRevision": "r7",
            "pending": {"id": "1317f6a0f966", "agent": "omo", "kind": "question", "title": "Choice",
                "question": "Which option do you choose between ALPHA and BETA?",
                "options": [{"label": "ALPHA", "description": "Choose ALPHA."},
                            {"label": "BETA", "description": "Choose BETA."}],
                "multiSelect": false}
        }}))
        .expect("the live prompt reads")
        .expect("a prompt is open")
    }

    #[test]
    fn no_prompt_is_none_and_another_shape_is_an_error() {
        assert_eq!(OpenPrompt::of(&json!({"session": {"pending": null}})), Ok(None));
        assert!(OpenPrompt::of(&json!({"session": {"pending": {"id": 3}}})).is_err());
        assert!(OpenPrompt::of(&json!({"pending": {}})).is_err());
    }

    #[test]
    fn the_live_choice_reads_and_shows_numbered_options() {
        let prompt = choice();
        assert_eq!(prompt.id, "1317f6a0f966");
        assert_eq!(prompt.screen_revision, "r7");
        assert!(!prompt.approval);
        let card = prompt.card();
        assert!(card.contains("1. ALPHA") && card.contains("2. BETA"), "{card}");
    }

    #[test]
    fn a_number_a_label_or_yes_answers_and_other_words_do_not() {
        let prompt = choice();
        assert_eq!(answer_of(&prompt, "1"), Some(json!({"optionIndex": 0})));
        assert_eq!(answer_of(&prompt, " beta. "), Some(json!({"optionIndex": 1})));
        assert_eq!(answer_of(&prompt, "yes"), Some(json!({"optionIndex": 0})));
        assert_eq!(answer_of(&prompt, "3"), None);
        assert_eq!(answer_of(&prompt, "what is the weather"), None);
        let free = OpenPrompt { custom: Some(2), ..prompt };
        assert_eq!(
            answer_of(&free, "neither"),
            Some(json!({"customText": "neither"}))
        );
    }
}
